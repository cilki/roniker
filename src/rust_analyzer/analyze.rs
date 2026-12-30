//! Source-file analysis: parse Rust with `syn` and extract type definitions.
//!
//! Everything in this module is compiled only under the `analyze` feature, so
//! the feature gate lives once on the `mod analyze;` declaration in the parent
//! rather than being repeated on each item.
use super::{
    EnumVariant, FieldInfo, GenericParam, RustAnalyzer, TypeInfo, TypeKind, declared_fields_mut,
    generic_arguments, is_custom_type, normalize_type_name, replace_paths,
};
use anyhow::{Context, Result};
use std::cell::Cell;
use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Component, Path, PathBuf};
use syn::ext::IdentExt;
use syn::visit_mut::VisitMut;
use syn::{Attribute, Fields, Item};

impl RustAnalyzer {
    /// Add a Rust source file to the analyzer.
    ///
    /// Parses the file and extracts all type definitions (structs, enums, type aliases).
    /// The module path is inferred from the file path, below the `src` directory
    /// of the package the file is in (e.g., `src/models/user.rs` ->
    /// `crate::models::user`). A file of another package than the one whose
    /// build script is running is registered under that package's crate name
    /// (`shared_types::models::user`). Without a `Cargo.toml` next to any `src`
    /// above the file, the first `src` component is taken for the crate root,
    /// and a path with no `src` component gets no prefix at all: its types are
    /// registered under their bare names.
    ///
    /// In a debug build `file_path` is also recorded on every type extracted
    /// from it and is what go-to-definition resolves to, so pass an absolute
    /// path: a relative one cannot be turned into the `file://` URL the LSP has
    /// to answer with, and definition requests then come back empty. A release
    /// build records no path at all, so none ends up embedded in the
    /// application, and go-to-definition is not offered.
    ///
    /// # Arguments
    /// * `file_path` - Absolute path to the Rust source file
    ///
    /// # Returns
    /// * `Ok(usize)` - Number of types extracted from the file
    /// * `Err` - If the file cannot be read or parsed
    pub fn add_file(&mut self, file_path: &Path) -> Result<usize> {
        let content = fs::read_to_string(file_path)
            .with_context(|| format!("Failed to read file: {}", file_path.display()))?;
        self.add_source(file_path, &content)
    }

    /// Add Rust source code to the analyzer with an associated file path.
    ///
    /// Parses the source and extracts all type definitions. The file need not
    /// exist; `file_path` is used exactly as [`RustAnalyzer::add_file`] uses it,
    /// both to infer the module path and, in a debug build, as the
    /// go-to-definition target, so the same absolute-path and `src`-component
    /// rules apply.
    ///
    /// # Arguments
    /// * `file_path` - Path to associate with this source (module path inference and, in debug builds, go-to-definition)
    /// * `source` - Rust source code to parse
    ///
    /// # Returns
    /// * `Ok(usize)` - Number of types extracted from the source
    /// * `Err` - If the source cannot be parsed
    pub fn add_source(&mut self, file_path: &Path, source: &str) -> Result<usize> {
        let building = std::env::var_os("CARGO_MANIFEST_DIR").map(PathBuf::from);
        self.add_source_built_by(file_path, source, building.as_deref())
    }

    /// [`RustAnalyzer::add_source`], run by the build script of the package in
    /// `building`.
    fn add_source_built_by(
        &mut self,
        file_path: &Path,
        source: &str,
        building: Option<&Path>,
    ) -> Result<usize> {
        let mut syntax_tree = syn::parse_file(source).with_context(|| {
            format!("Failed to parse Rust source from: {}", file_path.display())
        })?;
        let module_prefix = match Package::of(file_path) {
            Some(package) if package.is_in(building) => {
                self.imports.library = Some(package.library);
                module_path("crate", package.below_src)
            }
            Some(package) => {
                // `crate` is this package in its own source, and the one being
                // built everywhere else.
                NameCrate(&package.library).visit_file_mut(&mut syntax_tree);
                module_path(&package.library, package.below_src)
            }
            None => file_path_to_module_path(file_path),
        };
        Ok(self.add_items(
            &syntax_tree.items,
            &module_prefix,
            Some(file_path),
            &BuildCfg::from_env(),
        ))
    }

    /// Add Rust source code with a custom module prefix.
    ///
    /// Unlike `add_source`, this allows you to specify the module path directly
    /// instead of inferring it from a file path.
    ///
    /// # Arguments
    /// * `module_prefix` - The module path prefix (e.g., "crate::models")
    /// * `source` - Rust source code to parse
    ///
    /// # Returns
    /// * `Ok(usize)` - Number of types extracted from the source
    /// * `Err` - If the source cannot be parsed
    pub fn add_source_with_prefix(&mut self, module_prefix: &str, source: &str) -> Result<usize> {
        let syntax_tree = syn::parse_file(source).context("Failed to parse Rust source")?;
        Ok(self.add_items(
            &syntax_tree.items,
            module_prefix,
            None,
            &BuildCfg::from_env(),
        ))
    }

    /// Register the types defined by `items`, returning how many the cache
    /// grew by.
    fn add_items(
        &mut self,
        items: &[Item],
        module_prefix: &str,
        file_path: Option<&Path>,
        cfg: &BuildCfg,
    ) -> usize {
        let initial_count = self.type_cache.len();
        self.extract_types_from_items(items, module_prefix, file_path, cfg);
        self.follow_imports();
        self.type_cache.len() - initial_count
    }

    /// Rewrite every declared type, alias target and the root type that names
    /// a type through a re-export to the path the type is registered under.
    ///
    /// The file holding the `pub use` or the type itself may come after the
    /// one naming it, so a type that still names something unknown is gone
    /// over again with every file added, and only such a type.
    fn follow_imports(&mut self) {
        // A generic alias is registered with its parameters.
        let aliases: HashSet<String> = self
            .type_aliases
            .keys()
            .map(|alias| alias.split('<').next().unwrap_or(alias).to_string())
            .collect();
        let types = &self.type_cache;
        let constants = &self.imports.constants;
        let known = |path: &str| {
            types.contains_key(path) || aliases.contains(path) || constants.contains_key(path)
        };

        for (alias, target) in &mut self.type_aliases {
            if let (Some(followed), _) = self.imports.follow_in_type(target, alias, &known) {
                *target = followed;
            }
        }
        let mut unsettled = HashSet::new();
        let mut rewritten = Vec::new();
        for name in &self.imports.unsettled {
            let Some(mut info) = types.get(name).cloned() else {
                continue;
            };
            let mut changed = false;
            let declared_by = generic_name(name, &info.generics);
            for field in declared_fields_mut(&mut info) {
                let (followed, settled) =
                    self.imports
                        .follow_in_type(&field.type_name, &declared_by, &known);
                // What it was followed to may be an alias, whose own target
                // is not accounted for yet.
                if followed.is_some() || !settled {
                    unsettled.insert(name.clone());
                }
                if let Some(followed) = followed {
                    field.type_name = followed;
                    changed = true;
                }
            }
            if changed {
                rewritten.push(info);
            }
        }
        if let Some(root) = &mut self.root_type
            && let Some(followed) = self.imports.follow(root, &known, &mut HashSet::new())
            && known(&followed)
        {
            *root = followed;
        }
        self.imports.unsettled = unsettled;
        // Added anew, as what a re-export leads to may be an alias.
        for info in rewritten {
            self.add_type(info);
        }
    }

    /// Extract type definitions from a list of items, recursing into inline
    /// modules so structs/enums/aliases nested at any depth are picked up under
    /// their full module path. An item that `cfg` compiles out is skipped.
    fn extract_types_from_items(
        &mut self,
        items: &[Item],
        module_prefix: &str,
        file_path: Option<&Path>,
        cfg: &BuildCfg,
    ) {
        let names = ModuleNames::new(items, module_prefix, cfg);
        self.imports.record(module_prefix, &names);
        let hand_written = hand_written_deserialize(items, cfg);
        for item in items {
            match item {
                Item::Struct(item) if cfg.keeps(&item.attrs) => {
                    let name = qualified_name(module_prefix, &item.ident.unraw().to_string());
                    let generics = generic_params(&item.generics, module_prefix, &names);
                    let self_type = generic_name(&name, &generics);
                    let scope = Scope::new(module_prefix, Some(&self_type), &names, &generics);
                    self.imports.unsettled.insert(name);
                    self.add_type(TypeInfo {
                        unit: matches!(item.fields, Fields::Unit),
                        generics: generics.clone(),
                        ..type_info(
                            &item.ident,
                            &item.attrs,
                            TypeKind::Struct(extract_fields(&item.fields, &item.attrs, scope, cfg)),
                            module_prefix,
                            file_path,
                            &hand_written,
                        )
                    })
                }
                Item::Enum(item) if cfg.keeps(&item.attrs) => {
                    let name = qualified_name(module_prefix, &item.ident.unraw().to_string());
                    let generics = generic_params(&item.generics, module_prefix, &names);
                    let self_type = generic_name(&name, &generics);
                    let scope = Scope::new(module_prefix, Some(&self_type), &names, &generics);
                    let rename_all_fields =
                        serde_attributes::extract_serde_attributes(&item.attrs).rename_all_fields;
                    let variants = item
                        .variants
                        .iter()
                        .filter(|variant| cfg.keeps(&variant.attrs))
                        .filter_map(|variant| {
                            extract_variant(
                                variant,
                                &item.attrs,
                                rename_all_fields.as_deref(),
                                scope,
                                cfg,
                            )
                        })
                        .collect();
                    self.imports.unsettled.insert(name);
                    self.add_type(TypeInfo {
                        generics: generics.clone(),
                        ..type_info(
                            &item.ident,
                            &item.attrs,
                            TypeKind::Enum(variants),
                            module_prefix,
                            file_path,
                            &hand_written,
                        )
                    })
                }
                Item::Type(item) if cfg.keeps(&item.attrs) => {
                    let name = qualified_name(module_prefix, &item.ident.unraw().to_string());
                    let generics = generic_params(&item.generics, module_prefix, &names);
                    let scope = Scope::new(module_prefix, None, &names, &generics);
                    self.add_type_alias(&generic_name(&name, &generics), &scope.type_name(&item.ty))
                }
                Item::Const(item) if cfg.keeps(&item.attrs) => {
                    if let syn::Expr::Lit(syn::ExprLit {
                        lit: syn::Lit::Int(value),
                        ..
                    }) = &*item.expr
                    {
                        self.imports.constants.insert(
                            qualified_name(module_prefix, &item.ident.unraw().to_string()),
                            value.base10_digits().to_string(),
                        );
                    }
                }
                // Recurse into inline modules, extending the module path.
                Item::Mod(item) if cfg.keeps(&item.attrs) => {
                    if let Some((_, items)) = &item.content {
                        let nested_prefix =
                            qualified_name(module_prefix, &item.ident.unraw().to_string());
                        self.extract_types_from_items(items, &nested_prefix, file_path, cfg);
                    }
                }
                _ => {}
            }
        }
    }
}

/// The `cfg` the crate is being compiled under, as Cargo describes it to a
/// build script.
///
/// A field, variant or type behind a `#[cfg(...)]` that is off doesn't exist
/// in the application, so it is neither required nor accepted in its config
/// file: read as written, a `#[cfg(feature = "tls")] tls: TlsConfig` was a
/// `missing-required-field` on every document of a build without `tls`. The
/// build script that runs the analyzer is told the package's features
/// (`CARGO_FEATURE_<NAME>`) and every other `cfg` (`CARGO_CFG_<NAME>`, with the
/// values of a key such as `target_os` comma-separated) of the very build it
/// embeds the analyzer into, so the predicates are evaluated against those.
///
/// Anywhere else — a test, a tool that isn't a build script — Cargo sets none
/// of them, and every item is kept, as is any predicate this doesn't
/// understand.
struct BuildCfg(Option<HashMap<String, String>>);

impl BuildCfg {
    fn from_env() -> Self {
        Self::from_vars(std::env::vars())
    }

    /// The configuration described by `vars`, a build script's environment.
    /// Without `CARGO_CFG_TARGET_OS`, which Cargo always sets for one, `vars`
    /// is not a build script's, and nothing is compiled out.
    fn from_vars(vars: impl IntoIterator<Item = (String, String)>) -> Self {
        let vars: HashMap<String, String> = vars
            .into_iter()
            .filter(|(name, _)| {
                name.starts_with("CARGO_CFG_") || name.starts_with("CARGO_FEATURE_")
            })
            .collect();
        Self(vars.contains_key("CARGO_CFG_TARGET_OS").then_some(vars))
    }

    /// Whether every `#[cfg(...)]` among `attrs` holds.
    fn keeps(&self, attrs: &[Attribute]) -> bool {
        let Some(vars) = &self.0 else {
            return true;
        };
        attrs
            .iter()
            .filter(|attr| attr.path().is_ident("cfg"))
            .all(|attr| {
                attr.parse_args::<CfgPredicate>()
                    .map_or(true, |predicate| cfg_holds(&predicate, vars))
            })
    }
}

/// A `cfg` predicate: the `true` and `false` literals (stable since Rust
/// 1.88, and the usual way to switch an item off by hand), or a `Meta`, which
/// covers every other spelling but can't hold a literal.
enum CfgPredicate {
    Literal(bool),
    Meta(Box<syn::Meta>),
}

impl syn::parse::Parse for CfgPredicate {
    fn parse(input: syn::parse::ParseStream) -> syn::Result<Self> {
        if input.peek(syn::LitBool) {
            Ok(Self::Literal(input.parse::<syn::LitBool>()?.value))
        } else {
            input.parse().map(|meta| Self::Meta(Box::new(meta)))
        }
    }
}

/// Evaluates a `cfg` predicate against a build script's environment.
fn cfg_holds(predicate: &CfgPredicate, vars: &HashMap<String, String>) -> bool {
    let var =
        |prefix: &str, name: &str| format!("{prefix}{}", name.to_uppercase().replace('-', "_"));
    let predicate = match predicate {
        CfgPredicate::Literal(value) => return *value,
        CfgPredicate::Meta(meta) => &**meta,
    };
    match predicate {
        syn::Meta::Path(path) => match path.get_ident() {
            Some(name) => vars.contains_key(&var("CARGO_CFG_", &name.to_string())),
            None => true,
        },
        syn::Meta::NameValue(nv) => {
            let (
                Some(name),
                syn::Expr::Lit(syn::ExprLit {
                    lit: syn::Lit::Str(value),
                    ..
                }),
            ) = (nv.path.get_ident(), &nv.value)
            else {
                return true;
            };
            let value = value.value();
            if name == "feature" {
                vars.contains_key(&var("CARGO_FEATURE_", &value))
            } else {
                vars.get(&var("CARGO_CFG_", &name.to_string()))
                    .is_some_and(|values| values.split(',').any(|v| v == value))
            }
        }
        syn::Meta::List(list) => {
            let Ok(nested) = list.parse_args_with(
                syn::punctuated::Punctuated::<CfgPredicate, syn::Token![,]>::parse_terminated,
            ) else {
                return true;
            };
            if list.path.is_ident("all") {
                nested.iter().all(|p| cfg_holds(p, vars))
            } else if list.path.is_ident("any") {
                nested.iter().any(|p| cfg_holds(p, vars))
            } else if list.path.is_ident("not") && nested.len() == 1 {
                !cfg_holds(&nested[0], vars)
            } else {
                true
            }
        }
    }
}

/// The Cargo package a source file is in.
struct Package<'a> {
    manifest: PathBuf,
    /// The name its library goes by in the source of other crates, and in that
    /// of its own binaries.
    library: String,
    /// The file's path from the package's `src` directory.
    below_src: &'a Path,
}

impl<'a> Package<'a> {
    /// The package whose `src` directory holds `file_path`: the nearest `src`
    /// above it with a package's `Cargo.toml` next to it.
    fn of(file_path: &'a Path) -> Option<Self> {
        file_path
            .ancestors()
            .skip(1)
            .filter(|dir| dir.file_name().is_some_and(|name| name == "src"))
            .find_map(|src| {
                let manifest = src.parent()?.join("Cargo.toml");
                Some(Self {
                    library: library_name(&fs::read_to_string(&manifest).ok()?)?,
                    below_src: file_path.strip_prefix(src).ok()?,
                    manifest,
                })
            })
    }

    /// Whether this is the package in the directory `building`. Every package
    /// is, when nothing says which one is being built.
    fn is_in(&self, building: Option<&Path>) -> bool {
        building.is_none_or(|dir| {
            fs::canonicalize(&self.manifest).ok() == fs::canonicalize(dir.join("Cargo.toml")).ok()
        })
    }
}

/// The crate name of the library of the package `manifest` describes: the one
/// `[lib]` gives it, or else the package's, with its hyphens made underscores.
/// `None` for a workspace's manifest, which describes no package.
fn library_name(manifest: &str) -> Option<String> {
    let mut table = "";
    let (mut package, mut lib) = (None, None);
    for line in manifest.lines().map(str::trim) {
        if line.starts_with('[') {
            table = line.split('#').next().unwrap_or(line).trim();
        } else if let Some((key, value)) = line.split_once('=')
            && key.trim() == "name"
        {
            let name = value.trim().split(['"', '\'']).nth(1);
            match table {
                "[package]" => package = name,
                "[lib]" => lib = name,
                _ => {}
            }
        }
    }
    package.map(|package| lib.unwrap_or(package).replace('-', "_"))
}

/// Writes the crate name it holds wherever a path or a `use` says `crate`.
struct NameCrate<'a>(&'a str);

impl VisitMut for NameCrate<'_> {
    fn visit_ident_mut(&mut self, ident: &mut syn::Ident) {
        if ident == "crate" {
            *ident = syn::Ident::new(self.0, ident.span());
        }
    }
}

/// Convert the path of a file in no known package to a module path, taking its
/// first `src` component for the crate root.
///
/// Example: `"src/models/user.rs"` -> `"crate::models::user"`
fn file_path_to_module_path(file_path: &Path) -> String {
    let mut components = file_path.components();
    if !components.any(|c| c.as_os_str() == "src") {
        return String::new();
    }
    module_path("crate", components.as_path())
}

/// The path of the module in the file `below_src`, relative to the `src`
/// directory of the crate named `root`.
fn module_path(root: &str, below_src: &Path) -> String {
    let mut parts: Vec<&str> = below_src
        .components()
        .filter_map(|c| match c {
            Component::Normal(os) => os.to_str(),
            _ => None,
        })
        .collect();
    if let Some(last) = parts.last_mut() {
        *last = last.strip_suffix(".rs").unwrap_or(last);
        if matches!(*last, "lib" | "main" | "mod") {
            parts.pop();
        }
    }

    std::iter::once(root)
        .chain(parts)
        .collect::<Vec<_>>()
        .join("::")
}

/// The types among a module's `items` that implement serde's `Deserialize` by
/// hand (`impl<'de> Deserialize<'de> for Size`), by the name the module
/// declares each under.
///
/// The trait is told from another crate's `Deserialize` by the single lifetime
/// serde's takes. Only an impl written in the module that declares the type,
/// naming it by its bare name, is found: that is where one is written, and an
/// impl anywhere else would have to be matched against a type that may not
/// have been read yet.
fn hand_written_deserialize(items: &[Item], cfg: &BuildCfg) -> HashSet<String> {
    items
        .iter()
        .filter_map(|item| {
            let Item::Impl(item) = item else {
                return None;
            };
            let (trait_path, _) = item.trait_.as_ref()?;
            let deserialize = trait_path.segments.last()?;
            let syn::PathArguments::AngleBracketed(arguments) = &deserialize.arguments else {
                return None;
            };
            let syn::Type::Path(syn::TypePath {
                qself: None, path, ..
            }) = &*item.self_ty
            else {
                return None;
            };
            (cfg.keeps(&item.attrs)
                && deserialize.ident == "Deserialize"
                && arguments.args.len() == 1
                && matches!(arguments.args[0], syn::GenericArgument::Lifetime(_))
                && path.segments.len() == 1)
                .then(|| path.segments[0].ident.unraw().to_string())
        })
        .collect()
}

/// Whether `attrs` derive a `Deserialize` that reads something other than the
/// declaration it is put on: serde_repr's `Deserialize_repr`, which reads an
/// enum from its discriminant, or serde_with's `DeserializeFromStr`, which
/// reads a type from the string its `FromStr` parses.
fn derives_other_deserialize(attrs: &[Attribute]) -> bool {
    let mut found = false;
    for attr in attrs.iter().filter(|attr| attr.path().is_ident("derive")) {
        let _ = attr.parse_nested_meta(|meta| {
            found |= meta.path.segments.last().is_some_and(|derive| {
                derive.ident == "Deserialize_repr" || derive.ident == "DeserializeFromStr"
            });
            Ok(())
        });
    }
    found
}

/// The [`TypeInfo`] for a struct or enum named `ident`, declared with `attrs`
/// in a module whose types in `hand_written` implement `Deserialize` by hand.
fn type_info(
    ident: &syn::Ident,
    attrs: &[Attribute],
    kind: TypeKind,
    module_prefix: &str,
    file_path: Option<&Path>,
    hand_written: &HashSet<String>,
) -> TypeInfo {
    let start = ident.span().start();
    let serde_attrs = serde_attributes::extract_serde_attributes(attrs);
    // Only a struct's name is ever written in a document; an enum's value is
    // named by its variant, whatever the enum itself is renamed to.
    let rename = match kind {
        TypeKind::Struct(_) => serde_attrs.rename,
        TypeKind::Enum(_) => None,
    };
    let is_enum = matches!(kind, TypeKind::Enum(_));
    let not_externally_tagged = is_enum && (serde_attrs.tagged || serde_attrs.untagged);
    let untagged = is_enum && serde_attrs.untagged;
    TypeInfo {
        // serde names a type `r#type` declares `type`, as it does a field or a
        // variant (see `extract_variant`), and so does `ron`.
        name: qualified_name(module_prefix, &ident.unraw().to_string()),
        kind,
        docs: extract_docs(attrs),
        // The path travels into the application's binary with the rest of the
        // analyzer, so it is only kept where go-to-definition is served: a
        // release build would otherwise embed the absolute path of the
        // machine it was built on.
        source_file: file_path
            .filter(|_| cfg!(debug_assertions))
            .map(Path::to_path_buf),
        line: Some(start.line),
        column: Some(start.column),
        // Only a container `#[serde(default)]` makes the fields optional. A bare
        // `#[derive(Default)]` says nothing about deserialization: serde still
        // demands every field that has no default of its own, so counting the
        // derive here would suppress the missing-field diagnostic on exactly the
        // structs that need it most (`#[derive(Default, Deserialize)]` being the
        // usual shape of a config type). Serde rejects the attribute on an enum,
        // so for one this is always false.
        has_default: serde_attrs.has_default,
        rename_all: serde_attrs.rename_all,
        unit: false,
        generics: Vec::new(),
        rename,
        not_externally_tagged,
        untagged,
        custom_deserialize: serde_attrs.from
            || derives_other_deserialize(attrs)
            || hand_written.contains(&ident.unraw().to_string()),
    }
}

/// The [`EnumVariant`] for `variant`, of an enum declared with `enum_attrs`
/// whose `#[serde(rename_all_fields = "...")]` is `rename_all_fields`.
///
/// `None` for one carrying `#[serde(skip)]` or `#[serde(skip_deserializing)]`:
/// to serde the enum has no such variant, so no document can name it, and its
/// name is free for another variant to be renamed to.
fn extract_variant(
    variant: &syn::Variant,
    enum_attrs: &[Attribute],
    rename_all_fields: Option<&str>,
    scope: Scope<'_>,
    cfg: &BuildCfg,
) -> Option<EnumVariant> {
    let start = variant.ident.span().start();
    let serde_attrs = serde_attributes::extract_serde_attributes(&variant.attrs);
    if serde_attrs.skip {
        return None;
    }
    // serde lets a variant's own `rename_all` override the enum's
    // `rename_all_fields`, which is only the default for the variants that
    // don't say.
    let rename_all = serde_attrs
        .rename_all
        .or_else(|| rename_all_fields.map(str::to_string));
    let mut fields = extract_fields(&variant.fields, enum_attrs, scope, cfg);
    if serde_attrs.deserialize_with {
        fields = vec![read_with(fields)];
    }
    Some(EnumVariant {
        // A raw identifier (`r#Type`) is the name without its `r#` to serde,
        // and so to RON: the prefix only gets a keyword past the Rust parser.
        name: variant.ident.unraw().to_string(),
        fields,
        docs: extract_docs(&variant.attrs),
        line: Some(start.line),
        column: Some(start.column),
        rename: serde_attrs.rename,
        aliases: serde_attrs.aliases,
        other: serde_attrs.other,
        rename_all,
        parenthesized: !matches!(variant.fields, Fields::Unit),
    })
}

/// The one field a variant carrying `#[serde(with = "...")]` or
/// `#[serde(deserialize_with = "...")]` holds in place of `fields`, the ones
/// it declares.
///
/// serde reads such a variant as a newtype variant whatever its shape: it
/// hands the variant's content to the function, which returns the declared
/// fields' values — the one value for a single field, a tuple of them for
/// several, `()` for none. `unwrap_variant_newtypes` gives that function the
/// whole of the variant's parentheses, so `Pair("1,2")` is how a `Pair(u8, u8)`
/// read from a string is written, and even a unit variant takes parentheses.
/// The field is marked as read by a function, so nothing written there is
/// checked; its type is what the function returns, the best guess completion
/// and the quick-fixes have.
fn read_with(fields: Vec<FieldInfo>) -> FieldInfo {
    let type_name = match fields.as_slice() {
        [only] => only.type_name.clone(),
        _ => {
            let types: Vec<&str> = fields.iter().map(|f| f.type_name.as_str()).collect();
            format!("({})", types.join(", "))
        }
    };
    let docs = match fields.as_slice() {
        [only] if only.is_positional() => only.docs.clone(),
        _ => None,
    };
    FieldInfo {
        name: "0".to_string(),
        type_name,
        docs,
        deserialize_with: true,
        ..Default::default()
    }
}

/// Join a module prefix and a type name into a full path.
fn qualified_name(module_prefix: &str, name: &str) -> String {
    if module_prefix.is_empty() {
        name.to_string()
    } else {
        format!("{}::{}", module_prefix, name)
    }
}

/// The type and const parameters `generics` declares, in a module that brings
/// `names` into scope. Lifetime parameters are left out, since the arguments
/// they would pair with are stripped from a declared type before it is read.
fn generic_params(
    generics: &syn::Generics,
    module: &str,
    names: &ModuleNames,
) -> Vec<GenericParam> {
    let scope = Scope::new(module, None, names, &[]);
    generics
        .params
        .iter()
        .filter_map(|param| match param {
            syn::GenericParam::Type(param) => Some(GenericParam {
                name: param.ident.to_string(),
                default: param.default.as_ref().map(|(_, ty)| scope.type_name(ty)),
            }),
            syn::GenericParam::Const(param) => Some(GenericParam {
                name: param.ident.to_string(),
                default: param
                    .default
                    .as_ref()
                    .map(|(_, value)| quote::quote!(#value).to_string()),
            }),
            syn::GenericParam::Lifetime(_) => None,
        })
        .collect()
}

/// `name`, followed for a generic type or alias by its parameters in angle
/// brackets (`crate::ByName<V>`), which is how
/// [`RustAnalyzer::add_type_alias`] learns what to substitute the arguments of
/// a use (`ByName<u8>`) for, and what `Self` stands for in a generic type.
fn generic_name(name: &str, generics: &[GenericParam]) -> String {
    let params: Vec<&str> = generics.iter().map(|param| param.name.as_str()).collect();
    match params.is_empty() {
        true => name.to_string(),
        false => format!("{name}<{}>", params.join(", ")),
    }
}

/// Where a type is written, which is what the relative paths in it are relative
/// to: the module the item is declared in, and the struct or enum `Self` names
/// inside it. The item's own parameters are relative to nothing, and hide
/// whatever else the module calls by their names.
#[derive(Clone, Copy)]
struct Scope<'a> {
    module: &'a str,
    self_type: Option<&'a str>,
    names: &'a ModuleNames,
    generics: &'a [GenericParam],
}

/// The names a module brings into scope for the types declared in it: the
/// types, aliases and modules it declares itself, and the ones its `use`
/// items import.
///
/// A bare `Options` is looked up by any registered path ending in it, which
/// is ambiguous as soon as two modules each declare an `Options`: the field
/// was checked against whichever of the two the lookup met first, so a
/// correct document got another struct's fields reported as unknown or
/// missing, differently from one run of the server to the next. And a type
/// imported under another name (`use db::Options as DbOptions`) is
/// registered under no path ending in `DbOptions` at all, so every field
/// declared with it was an `unknown-type`.
#[derive(Debug, Clone, Default)]
struct ModuleNames {
    declared: HashSet<String>,
    /// The constants it declares, apart from `declared` because a `const N`
    /// of an alias's own hides them.
    constants: HashSet<String>,
    /// The name each `use` brings in, and the path it names — from the crate
    /// root where it can be spelled from there, as written otherwise.
    imports: HashMap<String, String>,
    /// The path of every `use path::*`, spelled like those of `imports`.
    globs: Vec<String>,
}

/// What the `use` items of each analyzed module bring into it, by the module's
/// path.
///
/// A type is registered under the module that declares it, but Rust lets it be
/// named through any module that imports it: with `mod server; pub use
/// server::ServerConfig;` in `crate::config`, the rest of the crate says
/// `crate::config::ServerConfig` for `crate::config::server::ServerConfig`.
/// The one is no tail of the other, so a field declared that way was an
/// `unknown-type`. Every `use` counts, `pub` or not: a private one is visible
/// to the modules inside, and one that isn't visible is not named.
#[derive(Debug, Clone, Default)]
pub(super) struct Imports {
    modules: HashMap<String, ModuleNames>,
    /// The name of the library of the package being built. Its types are
    /// registered under `crate`, which is what the library calls itself, but a
    /// `main.rs` next to its `lib.rs` is a crate of its own and names them
    /// `my_app::config::Server`.
    library: Option<String>,
    /// The value, in decimal, of every constant declared as an integer
    /// literal, by its path. An array's length is part of how a document
    /// writes it, and `[u16; CHANNELS]` names it no less than `[u16; 4]`.
    constants: HashMap<String, String>,
    /// The registered types with a field declared as something not known yet,
    /// which a file added later may account for.
    unsettled: HashSet<String>,
}

/// How many paths [`Imports::follow`] tries for one name. Valid source needs a
/// handful; this bounds a glob import that leads to ever longer paths, as
/// `use self::gen::*` does when a macro declares `gen` out of sight.
const MAX_FOLLOWED_PATHS: usize = 256;

impl Imports {
    pub(super) fn clear(&mut self) {
        *self = Self::default();
    }

    fn record(&mut self, module: &str, names: &ModuleNames) {
        // Files outside any `src` all share the empty path, and their imports
        // can't be told apart.
        if module.is_empty() {
            return;
        }
        // `main.rs` and `lib.rs` are both `crate`, so there may be some already.
        let module = self.modules.entry(module.to_string()).or_default();
        let ModuleNames {
            declared,
            constants,
            imports,
            globs,
        } = names.clone();
        module.declared.extend(declared);
        module.constants.extend(constants);
        module.imports.extend(imports);
        module.globs.extend(globs);
    }

    /// `type_name`, written in the declaration of `declared_by`, with every
    /// path in it that leads through an import followed to what it names and
    /// every constant replaced by its value, or `None` when there is neither;
    /// and whether every path in it is accounted for, so that no file added
    /// later has anything to say about it.
    fn follow_in_type(
        &self,
        type_name: &str,
        declared_by: &str,
        known: &dyn Fn(&str) -> bool,
    ) -> (Option<String>, bool) {
        // A generic of the standard library is told by its name and the `<`
        // after it, which is not part of the path.
        let is_std = |name: &str| !is_custom_type(&normalize_type_name(name));
        let is_number = |path: &str| path.starts_with(|c: char| c.is_ascii_digit());
        let is_settled = |path: &str| {
            known(path) || is_number(path) || is_std(path) || is_std(&format!("{path}<>"))
        };
        let module = declared_by.rsplit_once("::").map(|(module, _)| module);
        // The `N` of a `type Bytes<const N: usize> = [u8; N]` is the alias's
        // own, whatever else goes by that name, and so is a struct's.
        let is_parameter = |path: &str| {
            generic_arguments(declared_by.trim_start_matches(|c| c != '<'))
                .is_some_and(|(parameters, _)| parameters.iter().any(|p| p == path))
        };
        let settled = Cell::new(true);
        let followed = replace_paths(type_name, |path, after| {
            if is_parameter(path) {
                return None;
            }
            if let Some(value) = self.constants.get(path) {
                return Some((value.clone(), after));
            }
            if is_settled(path) {
                return None;
            }
            let followed = self
                .follow(path, known, &mut HashSet::new())
                .filter(|followed| is_settled(followed))
                // A name [`Scope::resolve`] left as written may come from one
                // of the module's glob imports.
                .or_else(|| {
                    self.follow(&format!("{}::{path}", module?), known, &mut HashSet::new())
                        .filter(|followed| is_settled(followed))
                });
            if followed.is_none() {
                settled.set(false);
            }
            followed.map(|followed| {
                let value = self.constants.get(&followed).cloned();
                (value.unwrap_or(followed), after)
            })
        });
        (followed, settled.get())
    }

    /// What `path`, spelled from the crate root, names once the imports it
    /// leads through are followed: a path `known` to be registered, or
    /// else one that ends outside the analyzed source (`std::time::Duration`).
    /// `None` when it leads through no import and isn't known. `visited` holds
    /// the paths being followed, as two modules may glob-import each other.
    fn follow(
        &self,
        path: &str,
        known: &dyn Fn(&str) -> bool,
        visited: &mut HashSet<String>,
    ) -> Option<String> {
        if known(path) {
            return Some(path.to_string());
        }
        if visited.len() == MAX_FOLLOWED_PATHS || !visited.insert(path.to_string()) {
            return None;
        }
        if let Some(library) = &self.library
            && let Some(rest) = path.strip_prefix(library.as_str())
            && rest.starts_with("::")
        {
            return self.follow(&format!("crate{rest}"), known, visited);
        }
        for (end, separator) in path.match_indices("::") {
            let Some(module) = self.modules.get(&path[..end]) else {
                continue;
            };
            let rest = &path[end + separator.len()..];
            let (name, tail) = rest.split_at(rest.find("::").unwrap_or(rest.len()));
            // `mod server; use server::server;` imports a function.
            if module.declared.contains(name) || module.constants.contains(name) {
                continue;
            }
            if let Some(target) = module.imports.get(name) {
                let target = format!("{target}{tail}");
                return Some(self.follow(&target, known, visited).unwrap_or(target));
            }
            let through_glob = module.globs.iter().find_map(|glob| {
                self.follow(&format!("{glob}::{rest}"), known, visited)
                    .filter(|followed| known(followed))
            });
            if through_glob.is_some() {
                return through_glob;
            }
        }
        None
    }
}

impl ModuleNames {
    fn new(items: &[Item], module: &str, cfg: &BuildCfg) -> Self {
        let mut names = Self::default();
        for item in items {
            let ident = match item {
                Item::Struct(item) if cfg.keeps(&item.attrs) => &item.ident,
                Item::Enum(item) if cfg.keeps(&item.attrs) => &item.ident,
                Item::Type(item) if cfg.keeps(&item.attrs) => &item.ident,
                Item::Mod(item) if cfg.keeps(&item.attrs) => &item.ident,
                Item::Const(item) if cfg.keeps(&item.attrs) => {
                    names.constants.insert(item.ident.unraw().to_string());
                    continue;
                }
                _ => continue,
            };
            names.declared.insert(ident.unraw().to_string());
        }

        let mut imports = Vec::new();
        let mut globs = Vec::new();
        for item in items {
            if let Item::Use(item) = item
                && cfg.keeps(&item.attrs)
                && item.leading_colon.is_none()
            {
                collect_imports(&item.tree, "", &mut imports, &mut globs);
            }
        }
        // A `use` path is resolved the way a type's path is, against what the
        // module declares — `use net::Options` where `mod net` is declared —
        // but not against the other imports.
        let scope = Scope::new(module, None, &names, &[]);
        let resolve = |path: String| scope.resolve(&path).unwrap_or(path);
        let imports = imports
            .into_iter()
            .map(|(name, path)| (name, resolve(path)))
            .collect();
        let globs = globs.into_iter().map(resolve).collect();
        Self {
            imports,
            globs,
            ..names
        }
    }
}

/// Every name `tree` imports, with the path it names, into `out`, and the path
/// of every glob, which spells out no name, into `globs`. `_` imports none at
/// all.
fn collect_imports(
    tree: &syn::UseTree,
    prefix: &str,
    out: &mut Vec<(String, String)>,
    globs: &mut Vec<String>,
) {
    let below = |ident: &syn::Ident| qualified_name(prefix, &ident.unraw().to_string());
    let mut import = |ident: &syn::Ident, name: &syn::Ident| {
        // `use a::b::{self}` imports `b` itself.
        let target = match ident == "self" {
            true => prefix.to_string(),
            false => below(ident),
        };
        let name = match name == "self" {
            true => prefix.rsplit("::").next().unwrap_or(prefix).to_string(),
            false => name.unraw().to_string(),
        };
        if name != "_" && !target.is_empty() {
            out.push((name, target));
        }
    };
    match tree {
        syn::UseTree::Path(path) => collect_imports(&path.tree, &below(&path.ident), out, globs),
        syn::UseTree::Name(name) => import(&name.ident, &name.ident),
        syn::UseTree::Rename(rename) => import(&rename.ident, &rename.rename),
        syn::UseTree::Glob(_) => globs.push(prefix.to_string()),
        syn::UseTree::Group(group) => {
            for tree in &group.items {
                collect_imports(tree, prefix, out, globs);
            }
        }
    }
}

impl<'a> Scope<'a> {
    fn new(
        module: &'a str,
        self_type: Option<&'a str>,
        names: &'a ModuleNames,
        generics: &'a [GenericParam],
    ) -> Self {
        Self {
            module,
            self_type,
            names,
            generics,
        }
    }

    /// The name of `ty` with every path in it that is relative to this scope
    /// — `self::Mode`, `super::Mode`, `Self` — spelled out from the crate root,
    /// the way the types it names are registered.
    ///
    /// Types are looked up by their registered path or any `::`-delimited tail
    /// of it, and a relative path is neither: `super::Mode` declared in
    /// `crate::config::inner` names `crate::config::Mode` and shares no tail
    /// with it. Left as written, a field declared that way was reported as an
    /// `unknown-type` on every document, and the value written for it was never
    /// checked or completed.
    fn type_name(self, ty: &syn::Type) -> String {
        let mut ty = ty.clone();
        PlainSpelling.visit_type_mut(&mut ty);
        let name = type_to_string(&ty);
        replace_paths(&name, |path, after| Some((self.resolve(path)?, after))).unwrap_or(name)
    }

    /// `path` from the crate root, if it is relative to this scope; `None` for
    /// one that already isn't, or that can't be spelled from the root.
    fn resolve(&self, path: &str) -> Option<String> {
        let mut segments = path.split("::").peekable();
        match *segments.peek()? {
            // `Self` alone is the type being declared. `Self::Assoc` names an
            // associated type, which a struct or enum doesn't have.
            "Self" => {
                return self
                    .self_type
                    .filter(|_| path == "Self")
                    .map(str::to_string);
            }
            "self" | "super" => {}
            first if self.generics.iter().any(|param| param.name == first) => return None,
            // A path that starts with a name the module declares is relative
            // to the module; one that starts with an imported name is
            // relative to what the import names.
            first if self.names.declared.contains(first) => {
                return Some(qualified_name(self.module, path));
            }
            first => {
                let target = self.names.imports.get(first)?;
                return Some(format!("{target}{}", &path[first.len()..]));
            }
        }

        let mut module = self.module;
        segments.next_if_eq(&"self");
        while segments.next_if_eq(&"super").is_some() {
            // `super` of the crate root doesn't compile; there is nothing above
            // `crate` to step to.
            if module != "crate" {
                module = module.rsplit_once("::").map_or("", |(parent, _)| parent);
            }
        }
        let resolved = segments.fold(module.to_string(), |path, name| qualified_name(&path, name));
        (!resolved.is_empty()).then_some(resolved)
    }
}

/// Takes out of a type what Rust lets it be written with that says nothing
/// about which type it is.
struct PlainSpelling;

impl VisitMut for PlainSpelling {
    /// A raw identifier is spelled without its `r#`, which is how the type it
    /// names was registered: `r#type::r#Kind` is `type::Kind`.
    fn visit_ident_mut(&mut self, ident: &mut syn::Ident) {
        *ident = ident.unraw();
    }

    /// `(u8)` is `u8`, and not the tuple its parentheses make it look like.
    fn visit_type_mut(&mut self, node: &mut syn::Type) {
        while let syn::Type::Paren(paren) = node {
            *node = (*paren.elem).clone();
        }
        syn::visit_mut::visit_type_mut(self, node);
    }

    /// An array's length is read back from the type's name in plain decimal:
    /// `[u8; 0x10]` and `[u8; 16usize]` are both `[u8; 16]`.
    fn visit_lit_int_mut(&mut self, node: &mut syn::LitInt) {
        *node = syn::LitInt::new(node.base10_digits(), node.span());
    }
}

/// Extract FieldInfo entries from the fields of a struct, or of a variant of an
/// enum, declared with `container_attrs`.
/// Unnamed (tuple) fields are named by their index among the fields `cfg`
/// leaves in, which is the index the compiled type has.
fn extract_fields(
    fields: &Fields,
    container_attrs: &[Attribute],
    scope: Scope<'_>,
    cfg: &BuildCfg,
) -> Vec<FieldInfo> {
    let allow_unvalidated = garde_attributes::allows_unvalidated(container_attrs);
    fields
        .iter()
        .filter(|field| cfg.keeps(&field.attrs))
        .enumerate()
        .map(|(index, field)| {
            let mut serde_attrs = serde_attributes::extract_serde_attributes(&field.attrs);
            serde_attributes::extract_serde_as(&field.attrs, &field.ty, &mut serde_attrs);
            let garde_attrs = garde_attributes::extract_garde_attributes(&field.attrs);
            let (name, line, column) = match &field.ident {
                Some(ident) => {
                    let start = ident.span().start();
                    // `pub r#type: String` is the field `type` to serde, which
                    // strips the `r#` a keyword needs in Rust; RON writes it as
                    // `type: ...`.
                    (
                        ident.unraw().to_string(),
                        Some(start.line),
                        Some(start.column),
                    )
                }
                None => (index.to_string(), None, None),
            };
            FieldInfo {
                name,
                type_name: scope.type_name(&field.ty),
                docs: extract_docs(&field.attrs),
                line,
                column,
                has_default: serde_attrs.has_default,
                rename: serde_attrs.rename,
                aliases: serde_attrs.aliases,
                skip: serde_attrs.skip,
                flatten: serde_attrs.flatten,
                deserialize_with: serde_attrs.deserialize_with,
                rules: garde_attrs.rules,
                skips_nested_rules: !garde_attrs.dive && (garde_attrs.present || allow_unvalidated),
            }
        })
        .collect()
}

/// The doc comment on an item, as the Markdown rustdoc would render it.
///
/// Each `///` line is a `#[doc]` of its own, and a `/** */` block is one
/// `#[doc]` spanning several lines. The text keeps its indentation relative to
/// the least indented line, the way rustdoc unindents it, because Markdown
/// reads meaning into indentation: trimming every line on its own flattened a
/// nested list item into its parent and stripped the indentation out of a code
/// block. A block comment also loses the ` * ` decoration down its left edge,
/// and the lines that are nothing but its opening and closing stars.
fn extract_docs(attrs: &[syn::Attribute]) -> Option<String> {
    let mut lines: Vec<String> = Vec::new();
    for attr in attrs {
        if !attr.path().is_ident("doc") {
            continue;
        }
        let Ok(nv) = attr.meta.require_name_value() else {
            continue;
        };
        if let syn::Expr::Lit(lit) = &nv.value
            && let syn::Lit::Str(s) = &lit.lit
        {
            lines.extend(doc_fragment_lines(&s.value()));
        }
    }

    let indent = lines
        .iter()
        .filter(|line| !line.trim().is_empty())
        .map(|line| line.len() - line.trim_start().len())
        .min()
        .unwrap_or(0);
    let lines: Vec<&str> = lines
        .iter()
        .map(|line| {
            let cut = line
                .char_indices()
                .take_while(|&(i, c)| i < indent && c.is_whitespace())
                .last()
                .map_or(0, |(i, c)| i + c.len_utf8());
            line[cut..].trim_end()
        })
        .collect();

    let first = lines.iter().position(|line| !line.is_empty())?;
    let last = lines.iter().rposition(|line| !line.is_empty())?;
    Some(lines[first..=last].join("\n"))
}

/// The lines of one `#[doc]` value. A `///` line is a single line already; a
/// `/** */` block is split, and its decoration removed: a first or last line
/// made only of `*`s, and a leading `*` that every line carries. As in rustdoc,
/// the first line is let off that last test, since the Javadoc style opens with
/// text on the `/**` line itself and starts the stars on the line below it.
fn doc_fragment_lines(value: &str) -> Vec<String> {
    let mut lines: Vec<&str> = value.lines().collect();
    if lines.len() <= 1 {
        return vec![value.to_string()];
    }

    let only_stars = |line: &str| line.trim().chars().all(|c| c == '*');
    if lines.first().is_some_and(|line| only_stars(line)) {
        lines.remove(0);
    }
    if lines.last().is_some_and(|line| only_stars(line)) {
        lines.pop();
    }

    let starred = lines
        .iter()
        .skip(1)
        .all(|line| line.trim().is_empty() || line.trim_start().starts_with('*'));
    lines
        .into_iter()
        .enumerate()
        .map(|(i, line)| match line.trim_start().strip_prefix('*') {
            Some(rest) if starred => rest.to_string(),
            _ if starred && i > 0 => String::new(),
            _ => line.to_string(),
        })
        .collect()
}

fn type_to_string(ty: &syn::Type) -> String {
    match ty {
        syn::Type::Path(type_path) => normalize_type_tokens(&quote::quote!(#type_path).to_string()),
        syn::Type::Reference(type_ref) => {
            let inner = type_to_string(&type_ref.elem);
            if type_ref.mutability.is_some() {
                format!("&mut {}", inner)
            } else {
                format!("&{}", inner)
            }
        }
        _ => normalize_type_tokens(&quote::quote!(#ty).to_string()),
    }
}

/// Render a `quote!`-tokenized type string as an idiomatic Rust type name.
///
/// `quote!(#ty).to_string()` puts a space between every token, so a field of
/// type `Vec<String>` comes out as `"Vec < String >"`. Those names are shown
/// to users verbatim in completions, hover, and inline type hints, so collapse
/// the spurious punctuation spacing back to the conventional form
/// (`Vec<String>`, `HashMap<String, u32>`, `crate::foo::Bar`).
fn normalize_type_tokens(s: &str) -> String {
    let mut out = s.to_string();
    for (from, to) in [
        (" :: ", "::"),
        (":: ", "::"),
        (" < ", "<"),
        (" > ", ">"),
        (" >", ">"),
        ("< ", "<"),
        (" , ", ", "),
        (" ,", ","),
        (" ; ", "; "),
        (" ;", ";"),
        ("& ", "&"),
    ] {
        out = out.replace(from, to);
    }
    out
}

/// Serde attributes that are understood, and those that are not.
///
/// `extract_serde_attributes` reads `default`, `rename`, `alias`, `rename_all`,
/// `rename_all_fields`, `skip`/`skip_deserializing`, `flatten`,
/// `with`/`deserialize_with` and `other`, and
/// `extract_serde_as` reads serde_with's `serde_as(as = ...)`, which comes to
/// the same as a `with`. `tag` and `untagged` are only noted, so that a value
/// naming no variant isn't reported as the wrong shape (for `untagged`, no
/// value at all), and so are `from` and `try_from`, so that a value written
/// as the type they name isn't held to the declaration. Every other serde
/// attribute is
/// silently ignored, which is harmless for the ones that only affect
/// serialization but not for these three, each of which changes the shape a
/// config file must use:
///
/// - `untagged` - the value carries no variant name, and nothing checks what it
///   carries instead, while a variant's name in front of it, which serde
///   rejects, is still accepted.
/// - `transparent` - the value is the single field's value, but the struct
///   check still demands a struct.
/// - `tag`/`content` - the variant name travels as a map key, so the tagged map
///   serde accepts goes unchecked while completion offers the bare variant name
///   serde rejects.
///
/// See <https://git.cilki.net/cilki/roniker/issues/72>.
mod serde_attributes {
    use syn::meta::ParseNestedMeta;
    use syn::{Attribute, LitStr, Token};

    #[derive(Default)]
    pub struct SerdeAttributes {
        pub has_default: bool,
        pub rename: Option<String>,
        pub aliases: Vec<String>,
        pub rename_all: Option<String>,
        /// `rename_all_fields = "..."` on an enum: the `rename_all` of every
        /// variant that doesn't carry one of its own.
        pub rename_all_fields: Option<String>,
        pub skip: bool,
        pub flatten: bool,
        pub deserialize_with: bool,
        /// `tag = "..."`: an enum that is internally or adjacently tagged.
        pub tagged: bool,
        /// `untagged`: an enum written as its variant's content alone.
        pub untagged: bool,
        /// `other`: the variant every undeclared variant name is read as.
        pub other: bool,
        /// `from = "..."` or `try_from = "..."` on a container: it is read as
        /// the type named and converted, not as what it declares.
        pub from: bool,
    }

    /// Extract serde attributes from a field, variant, or container attribute list.
    pub fn extract_serde_attributes(attrs: &[Attribute]) -> SerdeAttributes {
        let mut out = SerdeAttributes::default();

        for attr in attrs.iter().filter(|attr| attr.path().is_ident("serde")) {
            let _ = attr.parse_nested_meta(|meta| {
                if meta.path.is_ident("default") {
                    // #[serde(default)] or #[serde(default = "path")]
                    out.has_default = true;
                    if meta.input.peek(Token![=]) {
                        let _: LitStr = meta.value()?.parse()?;
                    }
                } else if meta.path.is_ident("rename") {
                    if let Some(name) = deserialize_name(&meta)? {
                        out.rename = Some(name);
                    }
                } else if meta.path.is_ident("alias") {
                    // #[serde(alias = "...")], repeatable
                    let lit: LitStr = meta.value()?.parse()?;
                    out.aliases.push(lit.value());
                } else if meta.path.is_ident("rename_all") {
                    if let Some(name) = deserialize_name(&meta)? {
                        out.rename_all = Some(name);
                    }
                } else if meta.path.is_ident("rename_all_fields") {
                    if let Some(name) = deserialize_name(&meta)? {
                        out.rename_all_fields = Some(name);
                    }
                } else if meta.path.is_ident("skip") || meta.path.is_ident("skip_deserializing") {
                    out.skip = true;
                } else if meta.path.is_ident("flatten") {
                    out.flatten = true;
                } else if meta.path.is_ident("with") || meta.path.is_ident("deserialize_with") {
                    // #[serde(with = "module")], #[serde(deserialize_with = "path")]
                    let _: LitStr = meta.value()?.parse()?;
                    out.deserialize_with = true;
                } else if meta.path.is_ident("tag") {
                    // #[serde(tag = "kind")], alone or with `content = "..."`
                    let _: LitStr = meta.value()?.parse()?;
                    out.tagged = true;
                } else if meta.path.is_ident("untagged") {
                    out.untagged = true;
                } else if meta.path.is_ident("other") {
                    out.other = true;
                } else if meta.path.is_ident("from") || meta.path.is_ident("try_from") {
                    // #[serde(from = "String")], #[serde(try_from = "u8")]
                    let _: LitStr = meta.value()?.parse()?;
                    out.from = true;
                } else if meta.input.peek(Token![=]) {
                    // Consume values of other attributes so parsing continues
                    let _: syn::Lit = meta.value()?.parse()?;
                } else if meta.input.peek(syn::token::Paren) {
                    // Consume parenthesized attributes like bound(...)
                    meta.parse_nested_meta(|inner| {
                        if inner.input.peek(Token![=]) {
                            let _: syn::Lit = inner.value()?.parse()?;
                        }
                        Ok(())
                    })?;
                }
                Ok(())
            });
        }

        out
    }

    /// What a serde_with `#[serde_as(as = "...")]` or
    /// `#[serde_as(deserialize_as = "...")]` on a field of type `ty` does to
    /// it. The `#[serde_as]` container macro rewrites each into a
    /// `#[serde(with = ...)]` / `#[serde(deserialize_with = ...)]` before serde
    /// sees the field, so the field is read by a function of its own exactly
    /// as with those: `#[serde_as(as = "DisplayFromStr")] port: u16` is written
    /// `port: "8080"`.
    ///
    /// The macro also adds `#[serde(default)]` when the field and the `as` type
    /// are both an `Option`, unless the attribute says `no_default` — so an
    /// `Option<u8>` read `as = "Option<DisplayFromStr>"` may be left out of the
    /// document, where one read through a plain `with` may not.
    ///
    /// `as` is a keyword, which `parse_nested_meta` refuses as a path, so the
    /// list is read as `name [= literal]` pairs of its own.
    pub fn extract_serde_as(attrs: &[Attribute], ty: &syn::Type, out: &mut SerdeAttributes) {
        use syn::ext::IdentExt;
        use syn::parse::Parser;

        fn entry(input: syn::parse::ParseStream) -> syn::Result<(syn::Ident, Option<syn::Lit>)> {
            let name = syn::Ident::parse_any(input)?;
            let value = match input.peek(Token![=]) {
                true => {
                    input.parse::<Token![=]>()?;
                    Some(input.parse()?)
                }
                false => None,
            };
            Ok((name, value))
        }
        let entries = |input: syn::parse::ParseStream| {
            syn::punctuated::Punctuated::<_, Token![,]>::parse_terminated_with(input, entry)
        };

        for attr in attrs.iter().filter(|attr| attr.path().is_ident("serde_as")) {
            let Ok(list) = attr.meta.require_list() else {
                continue;
            };
            let Ok(entries) = entries.parse2(list.tokens.clone()) else {
                continue;
            };

            let mut read_as = None;
            let mut no_default = false;
            for (name, value) in entries {
                if name == "as" || name == "deserialize_as" {
                    if let Some(syn::Lit::Str(lit)) = value {
                        read_as = Some(lit.parse::<syn::Type>().ok());
                    }
                } else if name == "no_default" {
                    no_default = true;
                }
            }

            let Some(as_type) = read_as else {
                continue;
            };
            out.deserialize_with = true;
            if !no_default && is_std_option(ty) && as_type.as_ref().is_some_and(is_std_option) {
                out.has_default = true;
            }
        }
    }

    /// Whether `ty` names `std::option::Option`, by the spellings serde_with
    /// itself recognizes when deciding to add a default: `Option`, and
    /// `std::option::Option` or `core::option::Option` with or without a
    /// leading `::`.
    fn is_std_option(ty: &syn::Type) -> bool {
        let syn::Type::Path(syn::TypePath {
            qself: None, path, ..
        }) = ty
        else {
            return false;
        };
        let names: Vec<_> = path.segments.iter().map(|s| s.ident.to_string()).collect();
        match names.as_slice() {
            [option] => path.leading_colon.is_none() && option == "Option",
            [krate, module, option] => {
                (krate == "std" || krate == "core") && module == "option" && option == "Option"
            }
            _ => false,
        }
    }

    /// The name a `rename`/`rename_all` attribute gives for deserializing:
    /// the value of `name = "..."`, or the `deserialize` half of
    /// `name(serialize = "...", deserialize = "...")`.
    fn deserialize_name(meta: &ParseNestedMeta) -> syn::Result<Option<String>> {
        if meta.input.peek(Token![=]) {
            let lit: LitStr = meta.value()?.parse()?;
            return Ok(Some(lit.value()));
        }
        let mut name = None;
        meta.parse_nested_meta(|inner| {
            let lit: LitStr = inner.value()?.parse()?;
            if inner.path.is_ident("deserialize") {
                name = Some(lit.value());
            }
            Ok(())
        })?;
        Ok(name)
    }
}

/// The `#[garde(...)]` attributes of <https://docs.rs/garde>, read as text: the
/// analyzer doesn't depend on garde, and evaluates no Rust, so an argument that
/// isn't a literal is kept only to be shown.
mod garde_attributes {
    use crate::rust_analyzer::{Bound, LengthMode, Rule};
    use proc_macro2::TokenStream;
    use syn::ext::IdentExt;
    use syn::parse::{Parse, ParseStream, Parser};
    use syn::punctuated::Punctuated;
    use syn::spanned::Spanned;
    use syn::{Attribute, Expr, ExprLit, ExprUnary, Lit, LitStr, Token, UnOp};

    #[derive(Default)]
    pub struct GardeAttributes {
        /// Whether the field has a `garde` attribute at all.
        pub present: bool,
        pub rules: Vec<Rule>,
        /// `dive`: the field's value is validated by its own type's rules.
        pub dive: bool,
    }

    /// One item of a rule list: `ascii`, `prefix("a")`.
    struct Item {
        name: String,
        /// What its parentheses hold; empty without any.
        args: TokenStream,
        source: String,
    }

    impl Parse for Item {
        fn parse(input: ParseStream) -> syn::Result<Self> {
            let ident = syn::Ident::parse_any(input)?;
            let name = ident.to_string();
            if !input.peek(syn::token::Paren) {
                return Ok(Self {
                    source: name.clone(),
                    name,
                    args: TokenStream::new(),
                });
            }
            let content;
            syn::parenthesized!(content in input);
            let args: TokenStream = content.parse()?;
            Ok(Self {
                source: format!("{name}({})", source_of(&args)),
                name,
                args,
            })
        }
    }

    /// One argument of `range` or `length`: `min = 1`, `chars`.
    struct Argument {
        name: String,
        value: Option<Expr>,
    }

    impl Parse for Argument {
        fn parse(input: ParseStream) -> syn::Result<Self> {
            let name = syn::Ident::parse_any(input)?.to_string();
            let value = match input.parse::<Option<Token![=]>>()? {
                Some(_) => Some(input.parse()?),
                None => None,
            };
            Ok(Self { name, value })
        }
    }

    /// The rules on a field. An attribute garde itself couldn't parse is
    /// skipped, since the application doesn't compile with it.
    pub fn extract_garde_attributes(attrs: &[Attribute]) -> GardeAttributes {
        let mut out = GardeAttributes::default();
        let mut items = Vec::new();
        for attr in attrs.iter().filter(|attr| attr.path().is_ident("garde")) {
            out.present = true;
            if let Ok(list) = attr.parse_args_with(Punctuated::<Item, Token![,]>::parse_terminated)
            {
                items.extend(list);
            }
        }
        out.dive = items.iter().any(|item| item.name == "dive");
        // An adapter replaces how each rule is checked by code of the
        // consumer's own, so none of them means what it says any more.
        let adapted = items.iter().any(|item| item.name == "adapt");
        out.rules = items
            .iter()
            .filter_map(|item| match (rule(item)?, adapted) {
                (_, true) => Some(Rule::Unchecked(item.source.clone())),
                (rule, false) => Some(rule),
            })
            .collect();
        out
    }

    /// Whether a container is `#[garde(allow_unvalidated)]`, which lets its
    /// fields go without an attribute as though each were `#[garde(skip)]`.
    pub fn allows_unvalidated(attrs: &[Attribute]) -> bool {
        attrs
            .iter()
            .filter(|attr| attr.path().is_ident("garde"))
            .filter_map(|attr| attr.parse_args::<Item>().ok())
            .any(|item| item.name == "allow_unvalidated")
    }

    /// The rule `item` declares, or `None` when it is no rule on the value.
    fn rule(item: &Item) -> Option<Rule> {
        let unchecked = || Rule::Unchecked(item.source.clone());
        let text = |rule: fn(String) -> Rule| {
            syn::parse2::<LitStr>(item.args.clone())
                .map_or_else(|_| unchecked(), |lit| rule(lit.value()))
        };
        Some(match item.name.as_str() {
            "skip" | "dive" | "adapt" | "rename" | "code" => return None,
            "ascii" => Rule::Ascii,
            "alphanumeric" => Rule::Alphanumeric,
            "prefix" => text(Rule::Prefix),
            "suffix" => text(Rule::Suffix),
            "contains" => text(Rule::Contains),
            "range" | "length" => bounded(item).unwrap_or_else(unchecked),
            "inner" => {
                let items = Punctuated::<Item, Token![,]>::parse_terminated
                    .parse2(item.args.clone())
                    .ok()?;
                let rules: Vec<Rule> = items.iter().filter_map(rule).collect();
                if rules.is_empty() {
                    return None;
                }
                Rule::Inner(rules)
            }
            _ => unchecked(),
        })
    }

    /// A `range` or `length` rule, or `None` for one with an argument the
    /// analyzer doesn't know or without a bound.
    fn bounded(item: &Item) -> Option<Rule> {
        let args = Punctuated::<Argument, Token![,]>::parse_terminated
            .parse2(item.args.clone())
            .ok()?;
        let (mut min, mut max) = (None, None);
        let mut mode = LengthMode::default();
        for Argument { name, value } in args {
            match (name.as_str(), value) {
                ("min", Some(value)) => min = Some(bound(&value)),
                ("max", Some(value)) => max = Some(bound(&value)),
                ("equal", Some(value)) => {
                    min = Some(bound(&value));
                    max = min.clone();
                }
                ("simple", None) => mode = LengthMode::Simple,
                ("bytes", None) => mode = LengthMode::Bytes,
                ("chars", None) => mode = LengthMode::Chars,
                ("graphemes", None) => mode = LengthMode::Graphemes,
                ("utf16", None) => mode = LengthMode::Utf16,
                _ => return None,
            }
        }
        if min.is_none() && max.is_none() {
            return None;
        }
        Some(match item.name.as_str() {
            "range" => Rule::Range { min, max },
            _ => Rule::Length { mode, min, max },
        })
    }

    fn bound(expr: &Expr) -> Bound {
        fn number(expr: &Expr) -> Option<String> {
            match expr {
                Expr::Lit(ExprLit {
                    lit: Lit::Int(int), ..
                }) => Some(int.base10_digits().to_string()),
                Expr::Lit(ExprLit {
                    lit: Lit::Float(float),
                    ..
                }) => Some(float.base10_digits().to_string()),
                Expr::Unary(ExprUnary {
                    op: UnOp::Neg(_),
                    expr,
                    ..
                }) => number(expr)
                    .filter(|digits| !digits.starts_with('-'))
                    .map(|digits| format!("-{digits}")),
                _ => None,
            }
        }
        match number(expr) {
            Some(digits) => Bound::Literal(digits),
            None => Bound::Expression(source_of(expr)),
        }
    }

    /// `tokens` as the source spells them, on one line.
    fn source_of(tokens: &impl quote::ToTokens) -> String {
        let tokens = tokens.to_token_stream();
        let source = tokens
            .span()
            .source_text()
            .unwrap_or_else(|| tokens.to_string());
        source.split_whitespace().collect::<Vec<_>>().join(" ")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rust_analyzer::{rename_all_field, rename_all_variant};
    use std::path::PathBuf;

    #[test]
    fn test_type_to_string_is_idiomatic() {
        let cases = [
            ("Vec<String>", "Vec<String>"),
            ("Option<u64>", "Option<u64>"),
            ("HashMap<String, u32>", "HashMap<String, u32>"),
            (
                "std::collections::HashMap<String, Vec<u8>>",
                "std::collections::HashMap<String, Vec<u8>>",
            ),
            ("(u8, u16)", "(u8, u16)"),
            ("[u8; 4]", "[u8; 4]"),
            ("&str", "&str"),
            ("&mut Foo", "&mut Foo"),
            ("Box<dyn Trait>", "Box<dyn Trait>"),
            ("crate::config::AppConfig", "crate::config::AppConfig"),
            ("::std::path::PathBuf", "::std::path::PathBuf"),
        ];
        for (input, expected) in cases {
            let ty: syn::Type = syn::parse_str(input).unwrap();
            assert_eq!(type_to_string(&ty), expected, "for input {input}");
        }
    }

    /// Doc comments keep the indentation Markdown reads meaning into — a code
    /// block's, a nested list item's — relative to the least indented line,
    /// and a block comment loses its ` * ` decoration.
    #[test]
    fn test_docs_keep_relative_indentation() {
        let docs_of = |item: &str| -> Option<String> {
            let item: syn::ItemStruct = syn::parse_str(item).unwrap();
            extract_docs(&item.attrs)
        };

        assert_eq!(
            docs_of(
                "/// For example:\n\
                 ///\n\
                 /// ```ron\n\
                 /// listeners: [\n\
                 ///     (port: 80),\n\
                 /// ]\n\
                 /// ```\n\
                 ///\n\
                 /// - `tcp`\n\
                 ///     - nested\n\
                 struct S;"
            )
            .as_deref(),
            Some(
                "For example:\n\n```ron\nlisteners: [\n    (port: 80),\n]\n```\n\n- `tcp`\n    - nested"
            )
        );
        assert_eq!(
            docs_of("/**\n * Line A\n *   indented B\n */\nstruct S;").as_deref(),
            Some("Line A\n  indented B")
        );
        // Javadoc style: text on the opening line, stars from the next one.
        // The stars are still decoration, not a Markdown list.
        assert_eq!(
            docs_of("/** Summary line.\n * More detail.\n *\n * - item\n */\nstruct S;").as_deref(),
            Some("Summary line.\nMore detail.\n\n- item")
        );
        assert_eq!(
            docs_of("/**\n    Plain block\n        indented\n*/\nstruct S;").as_deref(),
            Some("Plain block\n    indented")
        );
        assert_eq!(
            docs_of("/** One line. */\nstruct S;").as_deref(),
            Some("One line.")
        );
        assert_eq!(docs_of("///\n///\nstruct S;"), None);
        assert_eq!(docs_of("struct S;"), None);
    }

    #[test]
    fn test_rust_analyzer_serialization_roundtrip() {
        let mut analyzer = RustAnalyzer::with_root_type("crate::Test");
        analyzer.add_type(TypeInfo {
            name: "Test".to_string(),
            kind: TypeKind::Struct(vec![]),
            docs: None,
            source_file: None,
            line: None,
            column: None,
            has_default: false,
            ..Default::default()
        });

        let json = serde_json::to_string(&analyzer).unwrap();
        let deserialized: RustAnalyzer = serde_json::from_str(&json).unwrap();

        assert!(deserialized.get_type_info("Test").is_some());
        assert_eq!(deserialized.root_type, Some("crate::Test".to_string()));
    }

    #[test]
    fn test_add_source_with_prefix() {
        let mut analyzer = RustAnalyzer::new();

        let source = r#"
            /// A user in the system
            pub struct User {
                /// The user's unique ID
                pub id: u64,
                pub name: String,
            }

            pub enum Status {
                Active,
                Inactive,
            }
        "#;

        let count = analyzer
            .add_source_with_prefix("crate::models", source)
            .unwrap();

        assert_eq!(count, 2, "Should extract 2 types (User and Status)");

        let user = analyzer.get_type_info("crate::models::User");
        assert!(user.is_some(), "User type should exist");

        let user = user.unwrap();
        assert_eq!(user.docs, Some("A user in the system".to_string()));
        assert!(matches!(user.kind, TypeKind::Struct(_)));

        if let TypeKind::Struct(fields) = &user.kind {
            assert_eq!(fields.len(), 2);
            assert_eq!(fields[0].name, "id");
            assert_eq!(fields[0].docs, Some("The user's unique ID".to_string()));
        }

        let status = analyzer.get_type_info("crate::models::Status");
        assert!(status.is_some(), "Status type should exist");
    }

    /// Only a `struct Marker;` is a unit struct. One declared with empty braces
    /// or parentheses has no fields either, but `ron` spells it differently.
    #[test]
    fn test_unit_struct_is_told_apart_from_an_empty_one() {
        let mut analyzer = RustAnalyzer::new();
        analyzer
            .add_source_with_prefix(
                "",
                "pub struct Marker; pub struct Braced {} pub struct Parened(); pub struct Full { x: u8 }",
            )
            .unwrap();
        let unit = |name: &str| analyzer.get_type_info(name).unwrap().unit;
        assert!(unit("Marker"));
        assert!(!unit("Braced"));
        assert!(!unit("Parened"));
        assert!(!unit("Full"));
    }

    /// The same goes for an enum's variants: `Braced {}` and `Parened()` have
    /// no fields, but `ron` writes them `Braced()`, never as a bare name.
    #[test]
    fn test_unit_variant_is_told_apart_from_an_empty_one() {
        let mut analyzer = RustAnalyzer::new();
        analyzer
            .add_source_with_prefix(
                "",
                "pub enum Shape { Marker, Braced {}, Parened(), Full { x: u8 } }",
            )
            .unwrap();
        let shape = analyzer.get_type_info("Shape").unwrap();
        let unit = |name: &str| shape.find_variant(name).unwrap().is_unit();
        assert!(unit("Marker"));
        assert!(!unit("Braced"));
        assert!(!unit("Parened"));
        assert!(!unit("Full"));
    }

    /// `#[serde(other)]` marks the variant an undeclared name is read as, so
    /// `variant_read_as` falls back to it where `find_variant` finds nothing.
    #[test]
    fn test_serde_other_variant_is_read() {
        let mut analyzer = RustAnalyzer::new();
        analyzer
            .add_source_with_prefix(
                "",
                "pub enum Level { Low, #[serde(other)] Unknown } pub enum Strict { Low }",
            )
            .unwrap();
        let level = analyzer.get_type_info("Level").unwrap();
        assert!(level.find_variant("Medium").is_none());
        assert_eq!(level.variant_read_as("Medium").unwrap().name, "Unknown");
        assert_eq!(level.variant_read_as("Low").unwrap().name, "Low");
        let strict = analyzer.get_type_info("Strict").unwrap();
        assert!(strict.variant_read_as("Medium").is_none());
    }

    /// The source of `cfg_analyzer`: every kind of item behind a `cfg`.
    const CFG_SOURCE: &str = r#"
        pub struct Config {
            pub always: u8,
            #[cfg(feature = "tls")]
            pub tls: String,
            #[cfg(all(unix, not(feature = "tls")))]
            pub socket: String,
            #[cfg(any(target_os = "windows", target_os = "macos"))]
            pub registry: String,
            #[cfg(test)]
            pub mock: bool,
            #[cfg(false)]
            pub retired: u32,
            #[cfg(any(true, unix))]
            pub everywhere: bool,
        }
        pub enum Mode {
            Plain,
            #[cfg(feature = "fast-path")]
            Fast,
            #[cfg(all(feature = "fast-path", false))]
            Turbo,
        }
        pub struct Pair(#[cfg(windows)] pub u8, pub String);
        #[cfg(windows)]
        pub struct Paths { pub windows_dir: String }
        #[cfg(not(windows))]
        pub struct Paths { pub home: String }
        #[cfg(test)]
        mod tests { pub struct Fixture; }
    "#;

    /// `CFG_SOURCE` analyzed under the build-script environment `vars`.
    fn cfg_analyzer(vars: &[(&str, &str)]) -> RustAnalyzer {
        let mut analyzer = RustAnalyzer::new();
        let syntax = syn::parse_file(CFG_SOURCE).unwrap();
        let cfg = BuildCfg::from_vars(vars.iter().map(|(k, v)| (k.to_string(), v.to_string())));
        analyzer.add_items(&syntax.items, "crate", None, &cfg);
        analyzer
    }

    fn names(analyzer: &RustAnalyzer, type_name: &str) -> Vec<String> {
        match &analyzer.get_type_info(type_name).unwrap().kind {
            TypeKind::Struct(fields) => fields.iter().map(|f| f.name.clone()).collect(),
            TypeKind::Enum(variants) => variants.iter().map(|v| v.name.clone()).collect(),
        }
    }

    #[test]
    fn test_cfg_follows_the_build_script_environment() {
        let linux = cfg_analyzer(&[
            ("CARGO_CFG_TARGET_OS", "linux"),
            ("CARGO_CFG_UNIX", ""),
            ("CARGO_FEATURE_FAST_PATH", "1"),
        ]);
        assert_eq!(names(&linux, "Config"), ["always", "socket", "everywhere"]);
        assert_eq!(names(&linux, "Mode"), ["Plain", "Fast"]);
        // The compiled-out position doesn't count, so `String` is `.0`.
        assert_eq!(names(&linux, "Pair"), ["0"]);
        assert_eq!(names(&linux, "Paths"), ["home"]);
        assert!(linux.get_type_info("Fixture").is_none());

        let windows = cfg_analyzer(&[
            ("CARGO_CFG_TARGET_OS", "windows"),
            ("CARGO_CFG_WINDOWS", ""),
            ("CARGO_FEATURE_TLS", "1"),
        ]);
        assert_eq!(
            names(&windows, "Config"),
            ["always", "tls", "registry", "everywhere"]
        );
        assert_eq!(names(&windows, "Mode"), ["Plain"]);
        assert_eq!(names(&windows, "Pair"), ["0", "1"]);
        assert_eq!(names(&windows, "Paths"), ["windows_dir"]);
    }

    #[test]
    fn test_cfg_is_ignored_outside_a_build_script() {
        let analyzer = cfg_analyzer(&[("CARGO_FEATURE_TLS", "1")]);
        assert_eq!(
            names(&analyzer, "Config"),
            [
                "always",
                "tls",
                "socket",
                "registry",
                "mock",
                "retired",
                "everywhere"
            ]
        );
        assert_eq!(names(&analyzer, "Mode"), ["Plain", "Fast", "Turbo"]);
        assert!(analyzer.get_type_info("Fixture").is_some());
    }

    #[test]
    fn test_container_serde_default_marks_struct_optional() {
        let mut analyzer = RustAnalyzer::new();

        // A container `#[serde(default)]` without `#[derive(Default)]` (paired
        // with a manual `Default` impl) makes every field optional in serde, so
        // roniker must not treat the fields as required.
        let source = r#"
            #[serde(default)]
            pub struct ServerConfig {
                pub host: String,
                pub port: u16,
            }
        "#;

        analyzer.add_source_with_prefix("crate", source).unwrap();

        let info = analyzer
            .get_type_info("crate::ServerConfig")
            .expect("ServerConfig should exist");
        assert!(
            info.has_default,
            "container #[serde(default)] should mark the struct as having a default"
        );
    }

    /// `#[derive(Default)]` is about constructing a value in Rust, not about
    /// deserializing one: serde still refuses a document that leaves out a field
    /// with no default of its own. Treating the derive as a container
    /// `#[serde(default)]` silently switched off missing-field reporting for the
    /// most common config-struct shape there is.
    #[test]
    fn test_derive_default_alone_does_not_mark_struct_optional() {
        let mut analyzer = RustAnalyzer::new();

        let source = r#"
            #[derive(Debug, Clone, Default, Serialize, Deserialize)]
            pub struct ServerConfig {
                pub host: String,
                #[serde(default)]
                pub port: u16,
            }
        "#;

        analyzer.add_source_with_prefix("crate", source).unwrap();

        let info = analyzer
            .get_type_info("crate::ServerConfig")
            .expect("ServerConfig should exist");
        assert!(
            !info.has_default,
            "#[derive(Default)] without #[serde(default)] leaves fields required"
        );

        // The field-level attribute is still honored.
        let fields = info.fields().expect("struct fields");
        assert!(!fields[0].is_optional(), "host is required");
        assert!(fields[1].is_optional(), "port has #[serde(default)]");
    }

    /// An enum deriving `Default` chooses a variant when the field is absent
    /// altogether, which says nothing about that variant's own fields.
    #[test]
    fn test_derive_default_alone_does_not_mark_enum_optional() {
        let mut analyzer = RustAnalyzer::new();

        let source = r#"
            #[derive(Debug, Clone, Default, Serialize, Deserialize)]
            pub enum Mode {
                #[default]
                Dev,
                Prod { replicas: u32 },
            }
        "#;

        analyzer.add_source_with_prefix("crate", source).unwrap();

        let info = analyzer
            .get_type_info("crate::Mode")
            .expect("Mode should exist");
        assert!(
            !info.has_default,
            "#[derive(Default)] on an enum leaves variant fields required"
        );
    }

    #[test]
    fn test_add_source_with_file_path() {
        let mut analyzer = RustAnalyzer::new();

        let source = r#"
            pub struct Config {
                pub debug: bool,
            }
        "#;

        let file_path = PathBuf::from("src/settings/config.rs");
        let count = analyzer.add_source(&file_path, source).unwrap();

        assert_eq!(count, 1);

        // Should be accessible via the inferred module path
        let config = analyzer.get_type_info("crate::settings::config::Config");
        assert!(config.is_some(), "Config should be at inferred path");
    }

    /// The source path is the go-to-definition target, and it is embedded in
    /// the application along with the rest of the analyzer. A release build
    /// serves no go-to-definition, so it keeps no path to leak.
    #[test]
    fn test_source_file_is_only_kept_in_debug_builds() {
        let mut analyzer = RustAnalyzer::new();
        let file_path = PathBuf::from("/home/you/code/app/src/config.rs");
        analyzer
            .add_source(&file_path, "pub struct Config { pub debug: bool }")
            .unwrap();

        let config = analyzer
            .get_type_info("crate::config::Config")
            .expect("the module path is still inferred from the file path");
        let expected = cfg!(debug_assertions).then_some(file_path);
        assert_eq!(config.source_file, expected);
    }

    /// The module prefix derived from a file path is what a build script's root
    /// type has to line up with, so the rules are documented in the README and
    /// pinned here. The crate root is the *first* component named `src`, which
    /// an absolute path can just as well find above the crate itself.
    #[test]
    fn test_file_path_to_module_path() {
        for (path, expected) in [
            ("src/config.rs", "crate::config"),
            ("src/config/mod.rs", "crate::config"),
            ("src/lib.rs", "crate"),
            ("src/main.rs", "crate"),
            ("src", "crate"),
            ("/home/you/code/app/src/config.rs", "crate::config"),
            // A `src` directory above the crate is taken for the crate root.
            ("/home/you/src/app/src/config.rs", "crate::app::src::config"),
            // No `src` component at all: types keep their bare names.
            ("examples/data/config_types.rs", ""),
        ] {
            assert_eq!(
                file_path_to_module_path(&PathBuf::from(path)),
                expected,
                "module path for {path}"
            );
        }
    }

    /// The library a package's manifest declares, by the name Rust source uses.
    #[test]
    fn test_library_name() {
        for (manifest, expected) in [
            ("[package]\nname = \"my-app\" # hyphenated", Some("my_app")),
            (
                "[lib]\nname = 'core'\n[package] # late\nname=\"my-app\"",
                Some("core"),
            ),
            (
                "[package]\nname = \"app\"\n[[bin]]\nname = \"tool\"",
                Some("app"),
            ),
            ("[workspace]\nmembers = [\"app\"]", None),
        ] {
            assert_eq!(library_name(manifest).as_deref(), expected, "{manifest}");
        }
    }

    /// A type is named through its crate's name from every crate but its own:
    /// from the `main.rs` next to the `lib.rs` declaring it, and from another
    /// member of the workspace. The workspace is below a directory named `src`,
    /// which is no part of any module path, and both packages declare an
    /// `Options`.
    #[test]
    fn test_types_named_through_a_crate_name() {
        let root = std::env::temp_dir().join(format!("roniker-crates-{}/src", std::process::id()));
        let files = [
            ("Cargo.toml", "[workspace]\nmembers = [\"app\", \"shared\"]"),
            ("app/Cargo.toml", "[package]\nname = \"my-app\""),
            ("shared/Cargo.toml", "[package]\nname = \"shared-types\""),
            (
                "app/src/main.rs",
                "use my_app::{config::Server, LEN}; use shared_types::{net, Options, Tls as Cert};
                 pub struct Configuration {
                     a: Server, b: my_app::config::Options, c: [u8; LEN], d: Options,
                     e: Vec<net::Mode>, f: Cert, g: my_app::Missing, h: other::Options,
                 }",
            ),
            (
                "app/src/lib.rs",
                "pub mod config; pub const LEN: usize = 3;",
            ),
            (
                "app/src/config.rs",
                "pub struct Server { o: crate::config::Options } pub struct Options;",
            ),
            (
                "shared/src/lib.rs",
                "pub mod net; pub use crate::net::Tls; pub struct Options { t: crate::Tls }",
            ),
            (
                "shared/src/net/mod.rs",
                "pub struct Tls { o: super::Options } pub enum Mode { Fast }",
            ),
        ];
        for (path, content) in files {
            let path = root.join(path);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, content).unwrap();
        }

        let sources = files.iter().filter(|(path, _)| path.ends_with(".rs"));
        for sources in [
            sources.clone().collect::<Vec<_>>(),
            sources.rev().collect::<Vec<_>>(),
        ] {
            let mut analyzer = RustAnalyzer::with_root_type("my_app::Configuration");
            for (path, source) in sources {
                analyzer
                    .add_source_built_by(&root.join(path), source, Some(&root.join("app")))
                    .unwrap();
            }
            let types = |name: &str| -> Vec<String> {
                let info = analyzer.get_type_info(name).expect(name);
                let fields = info.fields().expect("a struct");
                fields.iter().map(|f| f.type_name.clone()).collect()
            };
            assert_eq!(analyzer.root_type.as_deref(), Some("crate::Configuration"));
            assert_eq!(
                types("crate::Configuration"),
                [
                    "crate::config::Server",
                    "crate::config::Options",
                    "[u8; 3]",
                    "shared_types::Options",
                    "Vec<shared_types::net::Mode>",
                    "shared_types::net::Tls",
                    "my_app::Missing",
                    "other::Options",
                ]
            );
            assert_eq!(types("crate::config::Server"), ["crate::config::Options"]);
            assert_eq!(types("shared_types::Options"), ["shared_types::net::Tls"]);
            assert_eq!(types("shared_types::net::Tls"), ["shared_types::Options"]);
        }
        fs::remove_dir_all(root.parent().unwrap()).unwrap();
    }

    /// Because a lookup accepts any `::`-delimited tail of a registered path,
    /// naming the root type by its bare name works whatever prefix the file
    /// path happened to produce — which is what the README recommends. Spelling
    /// out a prefix that doesn't match, on the other hand, resolves to nothing.
    #[test]
    fn test_root_type_resolves_by_bare_name_whatever_the_prefix() {
        let source = "pub struct Configuration { pub ephemeral: bool }";

        for path in [
            "/home/you/code/app/src/config.rs",
            "/home/you/code/app/src/main.rs",
            "/home/you/src/app/src/config.rs",
        ] {
            let mut analyzer = RustAnalyzer::with_root_type("Configuration");
            analyzer.add_source(&PathBuf::from(path), source).unwrap();
            assert!(
                analyzer.root_type_info().is_some(),
                "bare root type name should resolve for {path}"
            );
        }

        let mut analyzer = RustAnalyzer::with_root_type("crate::config::Configuration");
        analyzer
            .add_source(&PathBuf::from("/home/you/src/app/src/config.rs"), source)
            .unwrap();
        assert!(
            analyzer.root_type_info().is_none(),
            "an ancestor `src` registers crate::app::src::config::Configuration, \
             which crate::config::Configuration is not a tail of"
        );
    }

    #[test]
    fn test_add_type_directly() {
        let mut analyzer = RustAnalyzer::new();

        let type_info = TypeInfo {
            name: "crate::MyType".to_string(),
            kind: TypeKind::Struct(vec![FieldInfo {
                name: "value".to_string(),
                type_name: "i32".to_string(),
                docs: Some("The value".to_string()),
                line: None,
                column: None,
                has_default: false,
                ..Default::default()
            }]),
            docs: Some("My custom type".to_string()),
            source_file: None,
            line: None,
            column: None,
            has_default: false,
            ..Default::default()
        };

        analyzer.add_type(type_info);

        assert!(analyzer.has_type("crate::MyType"));
        assert_eq!(analyzer.type_count(), 1);
    }

    #[test]
    fn test_remove_type() {
        let mut analyzer = RustAnalyzer::new();

        analyzer.add_type(TypeInfo {
            name: "crate::ToRemove".to_string(),
            kind: TypeKind::Struct(vec![]),
            docs: None,
            source_file: None,
            line: None,
            column: None,
            has_default: false,
            ..Default::default()
        });

        assert!(analyzer.has_type("crate::ToRemove"));

        let removed = analyzer.remove_type("crate::ToRemove");
        assert!(removed.is_some());
        assert!(!analyzer.has_type("crate::ToRemove"));
    }

    #[test]
    fn test_clear() {
        let mut analyzer = RustAnalyzer::new();

        analyzer
            .add_source_with_prefix("crate", "pub struct A {} pub struct B {}")
            .unwrap();

        assert_eq!(analyzer.type_count(), 2);

        analyzer.clear();

        assert_eq!(analyzer.type_count(), 0);
    }

    #[test]
    fn test_type_alias() {
        let mut analyzer = RustAnalyzer::new();

        analyzer.add_type(TypeInfo {
            name: "crate::RealType".to_string(),
            kind: TypeKind::Struct(vec![]),
            docs: Some("The real type".to_string()),
            source_file: None,
            line: None,
            column: None,
            has_default: false,
            ..Default::default()
        });

        analyzer.add_type_alias("crate::AliasType", "crate::RealType");

        // Looking up the alias should return the real type
        let via_alias = analyzer.get_type_info("crate::AliasType");
        assert!(via_alias.is_some());
        assert_eq!(via_alias.unwrap().name, "crate::RealType");
    }

    /// A field declared through an alias has to read as the type the alias
    /// stands for: every type check downstream goes by the declared type's
    /// spelling, so `port: Port` for `type Port = u16` was an `unknown-type`
    /// with nothing written for it checked. Aliases declared after the struct,
    /// chained through each other, wrapped, inside a module or reached through
    /// a tail of their path all count, and so does a generic alias, with its
    /// arguments put in place of its parameters.
    #[test]
    fn test_type_alias_expanded_in_field_types() {
        let mut analyzer = RustAnalyzer::new();
        analyzer
            .add_source_with_prefix(
                "crate::config",
                r#"
                pub type Port = u16;

                pub struct Config {
                    pub port: Port,
                    pub backup: Option<Port>,
                    pub names: Names,
                    pub server: Srv,
                    pub tls: net::Cert,
                    pub pair: Pair<u8>,
                    pub qualified: crate::config::Port,
                    pub by_name: ByName<Port>,
                    pub nested: Option<Pair<ByName<Srv>>>,
                    pub borrowed: Text<'static, Port>,
                    pub unmatched: Pair<u8, u8>,
                }

                pub enum Mode {
                    Fixed(Port),
                    Named { name: Name },
                }

                pub type Names = Vec<Name>;
                pub type Name = String;
                pub type Srv = Server;
                pub type Pair<T> = (T, T);
                pub type ByName<V> = std::collections::HashMap<Name, V>;
                pub type Text<'a, T> = (std::borrow::Cow<'a, str>, T);

                pub struct Server {
                    pub host: Name,
                }

                pub mod net {
                    pub type Cert = std::path::PathBuf;
                }
                "#,
            )
            .unwrap();

        let field_types = |path: &str| -> Vec<String> {
            let info = analyzer.get_type_info(path).expect(path);
            match &info.kind {
                TypeKind::Struct(fields) => fields.iter().map(|f| f.type_name.clone()).collect(),
                TypeKind::Enum(variants) => variants
                    .iter()
                    .flat_map(|v| &v.fields)
                    .map(|f| f.type_name.clone())
                    .collect(),
            }
        };

        assert_eq!(
            field_types("crate::config::Config"),
            [
                "u16",
                "Option<u16>",
                "Vec<String>",
                "crate::config::Server",
                "std::path::PathBuf",
                "(u8, u8)",
                "u16",
                "std::collections::HashMap<String, u16>",
                "Option<(std::collections::HashMap<String, crate::config::Server>, std::collections::HashMap<String, crate::config::Server>)>",
                "(std::borrow::Cow<'a, str>, u16)",
                "crate::config::Pair<u8, u8>",
            ]
        );
        assert_eq!(field_types("crate::config::Mode"), ["u16", "String"]);
        assert_eq!(field_types("crate::config::Server"), ["String"]);

        // Nothing declared through an alias is left for the build-script check
        // to report, apart from the use with more arguments than the alias has
        // parameters.
        let unknown: Vec<_> = analyzer
            .validate_field_types()
            .into_iter()
            .map(|(_, field, _)| field)
            .collect();
        assert_eq!(unknown, ["unmatched"]);
    }

    /// A field type written relative to where it is declared — `self::`,
    /// `super::`, `Self` — names a type registered under its path from the
    /// crate root, and a type is only ever looked up by that path or a tail of
    /// it. Each has to be spelled from the root, wherever in the type it
    /// appears, or the field is an `unknown-type` in a crate that compiles.
    #[test]
    fn test_relative_paths_in_field_types_resolve_from_the_crate_root() {
        let mut analyzer = RustAnalyzer::new();
        analyzer
            .add_source_with_prefix(
                "crate::config",
                r#"
                pub struct App {
                    pub a: self::Mode,
                    pub b: Vec<self::inner::Deep>,
                    pub c: super::config::Mode,
                    pub d: Option<Box<Self>>,
                    pub e: Alias,
                    pub f: std::path::PathBuf,
                    pub g: <Mode as Trait>::Out,
                }

                pub type Alias = self::Mode;

                pub enum Mode {
                    Fast,
                    Chain(Vec<Self>),
                }

                pub mod inner {
                    pub struct Deep {
                        pub m: super::Mode,
                        pub n: std::collections::HashMap<String, super::super::config::Mode>,
                        pub o: self::super::inner::Deeper,
                    }
                    pub struct Deeper;
                }
                "#,
            )
            .unwrap();

        let field_types = |path: &str| -> Vec<String> {
            let info = analyzer.get_type_info(path).expect(path);
            match &info.kind {
                TypeKind::Struct(fields) => fields.iter().map(|f| f.type_name.clone()).collect(),
                TypeKind::Enum(variants) => variants
                    .iter()
                    .flat_map(|v| &v.fields)
                    .map(|f| f.type_name.clone())
                    .collect(),
            }
        };

        assert_eq!(
            field_types("crate::config::App"),
            [
                "crate::config::Mode",
                "Vec<crate::config::inner::Deep>",
                "crate::config::Mode",
                "Option<Box<crate::config::App>>",
                "crate::config::Mode",
                // Paths that name nothing the module declares or imports are
                // left exactly as written.
                "std::path::PathBuf",
                "<crate::config::Mode as Trait>::Out",
            ]
        );
        assert_eq!(
            field_types("crate::config::Mode"),
            ["Vec<crate::config::Mode>"]
        );
        assert_eq!(
            field_types("crate::config::inner::Deep"),
            [
                "crate::config::Mode",
                "std::collections::HashMap<String, crate::config::Mode>",
                "crate::config::inner::Deeper",
            ]
        );

        // Every one of them now names a registered type; only the associated
        // type, which no build script can register, is left over.
        let unknown: Vec<_> = analyzer
            .validate_field_types()
            .into_iter()
            .map(|(_, field, _)| field)
            .collect();
        assert_eq!(unknown, ["g"]);

        // Under a bare prefix, `self::` and `super::` have no module to name
        // and come off; `Self` is the type's bare name.
        let mut bare = RustAnalyzer::new();
        bare.add_source_with_prefix(
            "",
            "pub struct Node { pub kids: Vec<Self>, pub m: self::Mode, pub n: super::Mode }",
        )
        .unwrap();
        let info = bare.get_type_info("Node").unwrap();
        let types: Vec<&str> = info
            .fields()
            .unwrap()
            .iter()
            .map(|f| f.type_name.as_str())
            .collect();
        assert_eq!(types, ["Vec<Node>", "Mode", "Mode"]);
    }

    /// The names in a type that are no path from the module are left alone, and
    /// a module named after its file may hold a `-`.
    #[test]
    fn test_only_paths_from_the_module_are_resolved() {
        let mut analyzer = RustAnalyzer::new();
        analyzer
            .add_source_with_prefix(
                "crate::bin::my-tool",
                r#"
                mod a {}
                mod chrono {}
                type Port = u16;
                pub struct App<'a> {
                    pub name: Cow<'a, str>,
                    pub at: ::chrono::NaiveDate,
                    pub mode: Vec<self::Mode>,
                    pub next: Option<Box<Self>>,
                    pub port: Port,
                }
                pub enum Mode { Fast }
                "#,
            )
            .unwrap();
        let app = analyzer.get_type_info("App").unwrap();
        let types: Vec<&str> = app.all_fields().map(|f| f.type_name.as_str()).collect();
        assert_eq!(
            types,
            [
                "Cow<'a, str>",
                "::chrono::NaiveDate",
                "Vec<crate::bin::my-tool::Mode>",
                "Option<Box<crate::bin::my-tool::App>>",
                "u16",
            ]
        );
        assert!(analyzer.has_type("crate::bin::my-tool::Mode"));
    }

    /// A bare type name means the type the module declares or imports under
    /// that name, not whichever registered type happens to end in it: with an
    /// `Options` in two modules, a field of either was checked against the
    /// other's fields on some runs of the server. And a type imported under
    /// another name is registered under no path ending in that name, so it was
    /// an `unknown-type` without this.
    #[test]
    fn test_bare_and_imported_names_resolve_in_their_module() {
        let mut analyzer = RustAnalyzer::new();
        analyzer
            .add_source_with_prefix(
                "crate::config",
                r#"
                use db::Options as DbOptions;
                use net::{self as network, inner::Deep};
                use std::time::Duration;
                use serde::*;

                pub mod db {
                    pub struct Options { pub url: String }
                }

                pub mod net {
                    pub struct Options { pub port: u16 }

                    pub mod inner {
                        use super::Options;
                        use crate::config::db::{Options as Db};

                        pub struct Deep { pub net: Options, pub db: Db, pub v: Vec<Options> }
                    }
                }

                pub struct App {
                    pub db: DbOptions,
                    pub net: network::Options,
                    pub deep: Deep,
                    pub timeout: Duration,
                    pub unknown: Missing,
                }
                "#,
            )
            .unwrap();

        let field_types = |path: &str| -> Vec<String> {
            let info = analyzer.get_type_info(path).expect(path);
            info.fields()
                .unwrap()
                .iter()
                .map(|f| f.type_name.clone())
                .collect()
        };

        assert_eq!(
            field_types("crate::config::App"),
            [
                "crate::config::db::Options",
                "crate::config::net::Options",
                "crate::config::net::inner::Deep",
                // An import from outside the crate is spelled the way the
                // `use` spells it.
                "std::time::Duration",
                // A name nothing declares or imports is left as written.
                "Missing",
            ]
        );
        assert_eq!(
            field_types("crate::config::net::inner::Deep"),
            [
                "crate::config::net::Options",
                "crate::config::db::Options",
                "Vec<crate::config::net::Options>",
            ]
        );
    }

    /// An array's length decides how its value is written, so it is read
    /// however the source spells it: a literal of any form, or a constant
    /// declared as one, wherever that is and whichever file is added first.
    #[test]
    fn test_array_lengths_are_read_as_plain_numbers() {
        let files = [
            (
                "crate::config",
                r#"
                use crate::limits::{self, KEY_LEN, SLOTS as COUNT};
                const LOCAL: usize = 2;
                const COMPUTED: usize = LOCAL * 2;
                type Key = [u8; KEY_LEN];
                type Bytes<const LOCAL: usize> = [u8; LOCAL];
                pub struct App {
                    pub hex: [u8; 0x10],
                    pub suffixed: [u8; 1_0usize],
                    pub local: Option<[u8; LOCAL]>,
                    pub imported: [[u8; KEY_LEN]; COUNT],
                    pub by_module: [u8; limits::SLOTS],
                    pub by_path: [u8; crate::limits::SLOTS],
                    pub alias: Key,
                    pub generic: Bytes<0x3>,
                    pub computed: [u8; COMPUTED],
                    pub expression: [u8; LOCAL + 1],
                    pub parenthesized: Option<(u8)>,
                }
                pub mod inner {
                    use crate::limits::*;
                    const SLOTS: usize = 1 + 1;
                    pub enum Mode {
                        Pins([u8; super::LOCAL]),
                        Glob([u8; KEY_LEN]),
                        // Not the `SLOTS` the glob would bring in.
                        Own([u8; SLOTS]),
                    }
                }
                "#,
            ),
            (
                "crate::limits",
                "pub const KEY_LEN: usize = 4; pub const SLOTS: usize = 3;",
            ),
        ];
        for order in [[0, 1], [1, 0]] {
            let mut analyzer = RustAnalyzer::new();
            for file in order {
                let (module, source) = files[file];
                analyzer.add_source_with_prefix(module, source).unwrap();
            }
            let declared = |path: &str| -> Vec<String> {
                let info = analyzer.get_type_info(path).expect(path);
                info.all_fields().map(|f| f.type_name.clone()).collect()
            };
            assert_eq!(
                declared("crate::config::App"),
                [
                    "[u8; 16]",
                    "[u8; 10]",
                    "Option<[u8; 2]>",
                    "[[u8; 4]; 3]",
                    "[u8; 3]",
                    "[u8; 3]",
                    "[u8; 4]",
                    "[u8; 3]",
                    // The analyzer reads literals, and does no arithmetic.
                    "[u8; COMPUTED]",
                    "[u8; 2 + 1]",
                    "Option<u8>",
                ],
                "added in order {order:?}"
            );
            assert_eq!(
                declared("crate::config::inner::Mode"),
                ["[u8; 2]", "[u8; 4]", "[u8; SLOTS]"],
                "added in order {order:?}"
            );
        }
    }

    /// A type is registered where it is declared and named through whatever
    /// re-exports it, whichever of the files is added first.
    #[test]
    fn test_re_exported_names_resolve_to_the_declared_type() {
        let files = [
            (
                "crate::app",
                r#"
                use crate::config::{self, Level, Pairs, ServerConfig, Store as Db};
                use crate::config::{Span, Table};
                use crate::prelude::*;
                pub struct App {
                    pub server: ServerConfig,
                    pub servers: Vec<config::ServerConfig>,
                    pub level: Option<Level>,
                    pub db: Db,
                    pub limits: crate::prelude::Limits,
                    pub by_glob: Cap,
                    pub pairs: Pairs<ServerConfig>,
                    pub span: Span,
                    pub table: Table<String, Level>,
                    pub missing: config::Missing,
                }
                pub enum Mode { Run(ServerConfig), Named { db: Db } }
                "#,
            ),
            (
                "crate::config",
                r#"
                mod level;
                pub mod server;
                mod store;
                pub use level::*;
                pub use self::server::ServerConfig;
                pub use store::{Database as Store, limits::Limits, Pairs};
                pub use std::{collections::HashMap as Table, time::Duration as Span};
                generate!(mod hidden;);
                pub use self::hidden::*;
                "#,
            ),
            (
                "crate::config::server",
                "pub struct ServerConfig { pub port: u16 }",
            ),
            // The two glob imports lead back to each other.
            (
                "crate::config::level",
                "use super::*; pub enum Level { Low, High }",
            ),
            (
                "crate::config::store",
                r#"
                pub struct Database { pub url: String }
                pub type Pairs<T> = Vec<(T, T)>;
                pub mod limits { pub struct Limits { pub max: u8 } }
                "#,
            ),
            (
                "crate::prelude",
                "pub use crate::config::{Limits, Limits as Cap};",
            ),
        ];

        let check = |order: &[&(&str, &str)]| {
            let mut analyzer = RustAnalyzer::with_root_type("crate::prelude::Limits");
            for (module, source) in order {
                analyzer.add_source_with_prefix(module, source).unwrap();
            }
            let types = |fields: &[FieldInfo]| -> Vec<String> {
                fields.iter().map(|f| f.type_name.clone()).collect()
            };
            let app = analyzer.get_type_info("crate::app::App").unwrap();
            assert_eq!(
                types(app.fields().unwrap()),
                [
                    "crate::config::server::ServerConfig",
                    "Vec<crate::config::server::ServerConfig>",
                    "Option<crate::config::level::Level>",
                    "crate::config::store::Database",
                    "crate::config::store::limits::Limits",
                    "crate::config::store::limits::Limits",
                    "Vec<(crate::config::server::ServerConfig, \
                     crate::config::server::ServerConfig)>",
                    // A re-export of something outside the crate is what it
                    // names there.
                    "std::time::Duration",
                    "std::collections::HashMap<String, crate::config::level::Level>",
                    // Nothing re-exports it.
                    "crate::config::Missing",
                ]
            );
            let mode = analyzer.get_type_info("crate::app::Mode").unwrap();
            let TypeKind::Enum(variants) = &mode.kind else {
                panic!("Mode is an enum");
            };
            assert_eq!(
                types(&variants[0].fields),
                ["crate::config::server::ServerConfig"]
            );
            assert_eq!(
                types(&variants[1].fields),
                ["crate::config::store::Database"]
            );
            assert_eq!(
                analyzer.root_type_info().map(|t| t.name.as_str()),
                Some("crate::config::store::limits::Limits")
            );
        };
        check(&files.iter().collect::<Vec<_>>());
        check(&files.iter().rev().collect::<Vec<_>>());
    }

    /// Each use of a generic type is a type of its own, with its arguments where
    /// the declaration has its parameters, whichever file comes first.
    #[test]
    fn test_generic_type_is_read_with_its_arguments() {
        let mut analyzer = RustAnalyzer::with_root_type("App");
        for (module, source) in [
            (
                "crate::app",
                r#"
                use crate::net::{Limits, Mode};
                const N: usize = 7;
                pub struct Settings<T> {
                    pub plain: Limits<u32>,
                    pub list: Vec<Limits<Vec<Mode>>>,
                    pub tree: Tree<'static, Mode>,
                    pub bytes: Bytes<4>,
                    pub two: Two<u8>,
                    pub bare: Two,
                    pub root: T,
                }
                pub type App = Settings<Mode>;
                pub struct Tree<'a, T> { pub item: Cow<'a, T>, pub kids: Vec<Self>, pub own: Limits<T> }
                pub struct Bytes<const N: usize> { pub bytes: [u8; N] }
                pub struct Two<A = Mode, B = Vec<A>> { pub a: A, pub b: B }
                "#,
            ),
            (
                "crate::net",
                r#"
                pub struct T;
                pub struct Limits<T> { pub min: T, pub max: Option<T> }
                pub enum Mode { Fast }
                "#,
            ),
        ] {
            analyzer.add_source_with_prefix(module, source).unwrap();
        }
        assert_eq!(analyzer.validate_field_types(), []);

        // As the application has it.
        let json = serde_json::to_string(&analyzer).unwrap();
        let analyzer: RustAnalyzer = serde_json::from_str(&json).unwrap();
        let fields = |name: &str| -> Vec<String> {
            let info = analyzer.get_type_info(name).expect(name);
            info.all_fields().map(|f| f.type_name.clone()).collect()
        };
        let root = analyzer.root_type_info().unwrap();
        assert_eq!(root.written_name(), "Settings");
        assert_eq!(
            root.find_field("root").unwrap().type_name,
            "crate::net::Mode"
        );
        assert_eq!(fields("crate::net::Limits<u32>"), ["u32", "Option<u32>"]);
        assert_eq!(
            fields("crate::net::Limits<Vec<crate::net::Mode>>"),
            ["Vec<crate::net::Mode>", "Option<Vec<crate::net::Mode>>"]
        );
        // `Self` is the use it is in, whose own uses are found in turn.
        assert_eq!(
            fields(&root.find_field("tree").unwrap().type_name),
            [
                "Cow<'a, crate::net::Mode>",
                "Vec<crate::app::Tree<crate::net::Mode>>",
                "crate::net::Limits<crate::net::Mode>",
            ]
        );
        // The parameter hides the module's own `N`.
        assert_eq!(fields("crate::app::Bytes<4>"), ["[u8; 4]"]);
        assert_eq!(fields("crate::app::Two<u8>"), ["u8", "Vec<u8>"]);
        assert_eq!(
            fields("crate::app::Two"),
            ["crate::net::Mode", "Vec<crate::net::Mode>"]
        );
    }

    /// An alias named through a re-export stands for a type that may itself be
    /// named through one, in a file added later still.
    #[test]
    fn test_re_exported_alias_of_a_re_exported_type() {
        let mut analyzer = RustAnalyzer::new();
        for (module, source) in [
            (
                "crate::app",
                "use crate::net::Main; pub struct App { pub main: Main }",
            ),
            ("crate::net::alias", "pub type Main = crate::Server;"),
            ("crate::net", "pub use self::alias::Main;"),
            ("crate", "pub use crate::server::Server;"),
            ("crate::server", "pub struct Server { pub port: u16 }"),
        ] {
            analyzer.add_source_with_prefix(module, source).unwrap();
        }
        let app = analyzer.get_type_info("crate::app::App").unwrap();
        assert_eq!(app.fields().unwrap()[0].type_name, "crate::server::Server");
    }

    #[test]
    fn test_nested_inline_modules() {
        let mut analyzer = RustAnalyzer::new();

        // Modules nested more than one level deep, plus a type alias, must all
        // be extracted under their full module path.
        let source = r#"
            pub mod outer {
                pub struct OuterType {
                    pub a: i32,
                }

                pub mod middle {
                    pub mod inner {
                        pub struct DeepType {
                            pub b: i32,
                        }

                        pub type DeepAlias = DeepType;
                    }
                }
            }
        "#;

        analyzer.add_source_with_prefix("crate", source).unwrap();

        assert!(
            analyzer.get_type_info("crate::outer::OuterType").is_some(),
            "OuterType should be found"
        );
        assert!(
            analyzer
                .get_type_info("crate::outer::middle::inner::DeepType")
                .is_some(),
            "DeepType nested three modules deep should be found"
        );
        // The alias resolves to the deeply-nested type.
        assert!(
            analyzer
                .get_type_info("crate::outer::middle::inner::DeepAlias")
                .is_some(),
            "DeepAlias nested three modules deep should resolve"
        );
    }

    #[test]
    fn test_deserialize_pre_0_4_json() {
        // JSON produced by roniker 0.3.x, before the serde-attribute fields
        // (rename/skip/flatten/rename_all) existed. Must still deserialize.
        let json = r#"{
            "name": "crate::Config",
            "kind": {
                "Struct": [{
                    "name": "debug",
                    "type_name": "bool",
                    "docs": null,
                    "line": 3,
                    "column": 4,
                    "has_default": false
                }]
            },
            "docs": null,
            "source_file": null,
            "line": 1,
            "column": 0,
            "has_default": false
        }"#;
        let info: TypeInfo = serde_json::from_str(json).unwrap();
        assert_eq!(info.name, "crate::Config");
        assert_eq!(info.rename_all, None);
        let fields = info.fields().unwrap();
        assert_eq!(fields[0].name, "debug");
        assert_eq!(fields[0].rename, None);
        assert!(fields[0].aliases.is_empty());
        assert!(!fields[0].skip);
        assert!(!fields[0].flatten);

        let variant_json = r#"{
            "name": "Active",
            "fields": [],
            "docs": null,
            "line": null,
            "column": null
        }"#;
        let variant: EnumVariant = serde_json::from_str(variant_json).unwrap();
        assert_eq!(variant.name, "Active");
        assert_eq!(variant.rename, None);
    }

    /// `with` and `deserialize_with` mark the field they are on — a named
    /// field, a tuple struct's position, a variant's field — and only that
    /// one. The attributes sharing the list with one are still read, on
    /// either side of it, and the serialize-only half is not the reading
    /// direction.
    #[test]
    fn test_extract_deserialize_with() {
        let mut analyzer = RustAnalyzer::new();
        analyzer
            .add_source_with_prefix(
                "crate",
                r#"
                #[derive(serde::Deserialize)]
                pub struct Config {
                    #[serde(with = "humantime_serde")]
                    pub timeout: Duration,
                    #[serde(rename = "lvl", deserialize_with = "level_from_name", default)]
                    pub level: u8,
                    #[serde(serialize_with = "as_hex")]
                    pub mask: u32,
                    pub port: u16,
                }

                #[derive(serde::Deserialize)]
                pub struct Grace(#[serde(with = "humantime_serde")] pub Duration, pub u8);

                #[derive(serde::Deserialize)]
                pub enum Retry {
                    Every {
                        #[serde(with = "humantime_serde")]
                        interval: Duration,
                        jitter: bool,
                    },
                }
                "#,
            )
            .unwrap();

        let custom = |type_name: &str, field: &str| {
            let info = analyzer.get_type_info(type_name).unwrap();
            info.find_field(field).unwrap().deserialize_with
        };
        assert!(custom("crate::Config", "timeout"));
        assert!(custom("crate::Config", "level"));
        assert!(!custom("crate::Config", "mask"));
        assert!(!custom("crate::Config", "port"));
        assert!(custom("crate::Grace", "0"));
        assert!(!custom("crate::Grace", "1"));
        assert!(custom("crate::Retry", "interval"));
        assert!(!custom("crate::Retry", "jitter"));

        let level = analyzer.get_type_info("crate::Config").unwrap();
        let level = level.find_field("level").unwrap();
        assert_eq!(level.rename.as_deref(), Some("lvl"));
        assert!(level.has_default);
    }

    /// A variant read through `with` or `deserialize_with` is read as a
    /// newtype variant holding what the function returns: its one field's
    /// type, a tuple of its fields' types, or `()`. A `serialize_with` on a
    /// variant leaves it as declared.
    #[test]
    fn test_extract_deserialize_with_on_a_variant() {
        let mut analyzer = RustAnalyzer::new();
        analyzer
            .add_source_with_prefix(
                "crate",
                r#"
                #[derive(serde::Deserialize)]
                pub enum Op {
                    #[serde(deserialize_with = "parse")]
                    One(u32),
                    #[serde(with = "pair")]
                    Two(u8, Mode),
                    #[serde(deserialize_with = "point")]
                    Named { x: u8, y: u8 },
                    #[serde(deserialize_with = "nothing")]
                    Unit,
                    #[serde(serialize_with = "hex")]
                    Out(u8, u8),
                }
                pub enum Mode { Fast }
                "#,
            )
            .unwrap();
        let info = analyzer.get_type_info("crate::Op").unwrap();
        let TypeKind::Enum(variants) = &info.kind else {
            panic!("an enum")
        };
        let held = |index: usize| {
            let fields = &variants[index].fields;
            assert_eq!(fields.len(), 1, "{}", variants[index].name);
            assert!(fields[0].is_positional() && fields[0].deserialize_with);
            assert!(!variants[index].is_unit());
            fields[0].type_name.clone()
        };
        assert_eq!(held(0), "u32");
        assert_eq!(held(1), "(u8, crate::Mode)");
        assert_eq!(held(2), "(u8, u8)");
        assert_eq!(held(3), "()");
        assert_eq!(variants[4].fields.len(), 2);
        assert!(variants[4].fields.iter().all(|f| !f.deserialize_with));
    }

    /// A type that isn't read by serde's derive of its declaration is marked:
    /// one that implements `Deserialize` by hand, one converted `from` or
    /// `try_from` another type, and one deriving serde_repr's or serde_with's
    /// `Deserialize`. Nothing else is: not a type that only implements
    /// `Serialize` by hand, another crate's `Deserialize` trait, or the type a
    /// module's hand-written impl is not for.
    #[test]
    fn test_extract_custom_deserialize() {
        let mut analyzer = RustAnalyzer::new();
        analyzer
            .add_source_with_prefix(
                "crate",
                r#"
                pub struct Size { pub bytes: u64 }
                impl<'de> Deserialize<'de> for Size {
                    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
                        String::deserialize(d)?.parse().map_err(D::Error::custom)
                    }
                }

                pub enum Level { Low, High }
                impl<'de> serde::Deserialize<'de> for Level {}

                pub struct Wrapper<T>(pub T);
                impl<'de, T: FromStr> Deserialize<'de> for Wrapper<T> {}

                #[derive(Deserialize)]
                #[serde(rename_all = "camelCase", try_from = "String")]
                pub struct Port { pub number: u16 }

                #[derive(Deserialize)]
                #[serde(from = "u16")]
                pub enum Scale { Small, Big }

                #[derive(Debug, serde_repr::Deserialize_repr)]
                #[repr(u8)]
                pub enum Priority { Low = 1, High = 2 }

                #[derive(Debug, DeserializeFromStr, Clone)]
                pub struct Pattern { regex: Regex }

                #[derive(Debug, Deserialize)]
                #[serde(into = "String")]
                pub struct Plain { pub size: Size }
                impl Serialize for Plain {}
                impl<'a> From<&'a str> for Plain {}

                pub struct Archived { pub n: u8 }
                impl<D: Fallible> rkyv::Deserialize<Archived, D> for Archived {}

                pub mod inner {
                    #[derive(Deserialize)]
                    pub struct Size { pub bytes: u64 }
                }
                "#,
            )
            .unwrap();

        let custom = |name: &str| analyzer.get_type_info(name).unwrap().custom_deserialize;
        for name in [
            "Size", "Level", "Wrapper", "Port", "Scale", "Priority", "Pattern",
        ] {
            assert!(custom(&format!("crate::{name}")), "{name}");
        }
        for name in ["Plain", "Archived", "inner::Size"] {
            assert!(!custom(&format!("crate::{name}")), "{name}");
        }

        // The attribute sharing a list with `try_from` is still read.
        let port = analyzer.get_type_info("crate::Port").unwrap();
        assert_eq!(port.rename_all.as_deref(), Some("camelCase"));
    }

    /// serde_with's `#[serde_as(as = "...")]` and `deserialize_as` are a
    /// `with` by another name: the `#[serde_as]` macro rewrites them into one.
    /// It also gives an `Option` field read as an `Option` a default unless
    /// told `no_default`, which a plain `with` never gets.
    #[test]
    fn test_extract_serde_as() {
        let mut analyzer = RustAnalyzer::new();
        analyzer
            .add_source_with_prefix(
                "crate",
                r#"
                #[serde_with::serde_as]
                #[derive(serde::Deserialize)]
                pub struct Config {
                    #[serde_as(as = "DisplayFromStr")]
                    pub port: u16,
                    #[serde(rename = "secs")]
                    #[serde_as(deserialize_as = "DurationSeconds<u64>")]
                    pub timeout: Duration,
                    #[serde_as(as = "Option<DisplayFromStr>")]
                    pub retries: Option<u8>,
                    #[serde_as(as = "std::option::Option<DisplayFromStr>", no_default)]
                    pub strict: Option<u8>,
                    #[serde_as(as = "DisplayFromStr")]
                    pub whole: Option<u8>,
                    #[serde_as(serialize_as = "DisplayFromStr")]
                    pub mask: u32,
                }

                #[serde_with::serde_as]
                #[derive(serde::Deserialize)]
                pub enum Retry {
                    Every(#[serde_as(as = "DurationSeconds")] Duration, u8),
                }
                "#,
            )
            .unwrap();

        let config = analyzer.get_type_info("crate::Config").unwrap();
        let field = |name: &str| config.find_field(name).unwrap();
        assert!(field("port").deserialize_with);
        assert!(!field("port").is_optional());
        assert!(field("timeout").deserialize_with);
        assert_eq!(field("timeout").rename.as_deref(), Some("secs"));
        assert!(field("retries").deserialize_with);
        assert!(field("retries").is_optional());
        assert!(field("strict").deserialize_with);
        assert!(!field("strict").is_optional());
        // An `Option` read as something else gets no default from the macro.
        assert!(field("whole").deserialize_with);
        assert!(!field("whole").is_optional());
        assert!(!field("mask").deserialize_with);

        let retry = analyzer.get_type_info("crate::Retry").unwrap();
        let TypeKind::Enum(variants) = &retry.kind else {
            panic!("Retry is an enum");
        };
        assert!(variants[0].fields[0].deserialize_with);
        assert!(!variants[0].fields[1].deserialize_with);
    }

    #[test]
    fn test_extract_serde_attributes() {
        let mut analyzer = RustAnalyzer::new();
        analyzer
            .add_source_with_prefix(
                "crate",
                r#"
                #[derive(serde::Deserialize)]
                #[serde(rename_all = "camelCase", rename(deserialize = "Cfg"))]
                pub struct Config {
                    pub max_connections: u32,
                    #[serde(rename = "kind")]
                    pub config_kind: String,
                    #[serde(default = "default_timeout")]
                    pub timeout_ms: u64,
                    #[serde(skip)]
                    pub runtime_state: String,
                    #[serde(flatten)]
                    pub extra: Extra,
                }

                #[derive(serde::Deserialize)]
                pub struct Extra {
                    pub verbose: bool,
                }

                #[derive(serde::Deserialize)]
                #[serde(rename_all = "snake_case", rename = "M")]
                pub enum Mode {
                    FastMode,
                    #[serde(rename = "legacy")]
                    OldMode,
                }
                "#,
            )
            .unwrap();

        let config = analyzer.get_type_info("crate::Config").unwrap();
        assert_eq!(config.rename_all.as_deref(), Some("camelCase"));
        // A struct is written under its container rename; an enum's own name
        // never is, so its rename is not kept.
        assert_eq!(config.written_name(), "Cfg");
        assert!(std::ptr::eq(
            analyzer.get_written_type("Cfg").unwrap(),
            config
        ));
        assert_eq!(
            analyzer
                .get_type_info("crate::Extra")
                .unwrap()
                .written_name(),
            "Extra"
        );

        let kind = config.find_field("config_kind").unwrap();
        assert_eq!(kind.rename.as_deref(), Some("kind"));

        let timeout = config.find_field("timeout_ms").unwrap();
        assert!(timeout.has_default, "default = \"path\" sets has_default");

        assert!(config.find_field("runtime_state").unwrap().skip);
        assert!(config.find_field("extra").unwrap().flatten);

        let mode = analyzer.get_type_info("crate::Mode").unwrap();
        assert_eq!(mode.rename_all.as_deref(), Some("snake_case"));
        assert_eq!(mode.rename, None);
        let old = mode.find_variant("legacy").unwrap();
        assert_eq!(old.name, "OldMode");
        assert_eq!(old.rename.as_deref(), Some("legacy"));

        // Serialized-name resolution built on the extracted attributes
        assert_eq!(
            config
                .find_field("max_connections")
                .unwrap()
                .serialized_name(config.rename_all.as_deref()),
            "maxConnections"
        );
        assert_eq!(
            kind.serialized_name(config.rename_all.as_deref()),
            "kind",
            "explicit rename overrides rename_all"
        );
        assert_eq!(old.serialized_name(mode.rename_all.as_deref()), "legacy");
        assert_eq!(
            mode.find_variant("fast_mode")
                .unwrap()
                .serialized_name(mode.rename_all.as_deref()),
            "fast_mode"
        );

        // Lookup by serialized name only: serde rejects the Rust name of a
        // field that rename_all renames
        assert!(
            analyzer
                .field_written_as(config, "maxConnections")
                .is_some()
        );
        assert!(
            analyzer
                .field_written_as(config, "max_connections")
                .is_none()
        );

        // Every variant lookup goes through EnumVariant::accepts_name, which
        // matches the serialized name or an alias exactly, as serde does:
        // the Rust name of a renamed variant and any other capitalization are
        // "no such enum variant" to `ron`.
        let rename_all = mode.rename_all.as_deref();
        assert!(mode.find_variant("fast_mode").is_some(), "rename_all");
        for rejected in ["FastMode", "fastmode", "FAST_MODE", "Fast_Mode"] {
            assert!(
                mode.find_variant(rejected).is_none(),
                "serde does not accept '{rejected}' for FastMode"
            );
        }
        assert!(mode.find_variant("legacy").is_some(), "explicit rename");
        assert!(
            mode.find_variant("OldMode").is_none(),
            "an explicit rename retires the Rust name"
        );
        assert!(mode.find_variant("nonsense").is_none());
        assert!(!old.accepts_name("old_mode", rename_all), "rename wins");

        // effective_fields: skip excluded, flatten expanded, names serialized
        let effective = config.effective_fields(&analyzer);
        let names: Vec<&str> = effective.iter().map(|(n, _)| n.as_str()).collect();
        assert_eq!(
            names,
            vec!["maxConnections", "kind", "timeoutMs", "verbose"]
        );
        assert!(!config.has_unresolved_flatten(&analyzer));

        let config = config.clone();
        analyzer.remove_type("crate::Extra");
        assert!(config.has_unresolved_flatten(&analyzer));
    }

    #[test]
    fn test_extract_field_aliases() {
        let mut analyzer = RustAnalyzer::new();
        analyzer
            .add_source_with_prefix(
                "crate",
                r#"
                #[derive(serde::Deserialize)]
                pub struct Config {
                    #[serde(alias = "old_port", alias = "legacy_port")]
                    pub port: u16,
                    pub host: String,
                }
                "#,
            )
            .unwrap();

        let config = analyzer.get_type_info("crate::Config").unwrap();
        let port = config.find_field("port").unwrap();
        assert_eq!(port.aliases, vec!["old_port", "legacy_port"]);
        assert!(config.find_field("host").unwrap().aliases.is_empty());

        // An alias is an accepted deserialization name; the canonical serialized
        // name is unchanged.
        assert!(port.accepts_name("port", None));
        assert!(port.accepts_name("old_port", None));
        assert!(port.accepts_name("legacy_port", None));
        assert!(!port.accepts_name("nonsense", None));

        // Lookup by alias resolves to the field
        assert!(analyzer.field_written_as(config, "old_port").is_some());
    }

    /// A skipped variant isn't registered, so nothing offers it, and its name
    /// is left to the variant renamed to it.
    #[test]
    fn test_extract_variant_aliases_and_skip() {
        let mut analyzer = RustAnalyzer::new();
        analyzer
            .add_source_with_prefix(
                "crate",
                r#"
                pub enum Mode {
                    #[serde(alias = "production", alias = "live")]
                    Prod,
                    #[serde(skip)]
                    Dev,
                    #[serde(rename = "Dev")]
                    Development,
                    #[serde(skip_deserializing)]
                    Internal,
                }
                "#,
            )
            .unwrap();

        let mode = analyzer.get_type_info("crate::Mode").unwrap();
        let TypeKind::Enum(variants) = &mode.kind else {
            panic!("expected an enum");
        };
        let names: Vec<&str> = variants.iter().map(|v| v.name.as_str()).collect();
        assert_eq!(names, ["Prod", "Development"]);
        assert_eq!(variants[0].aliases, ["production", "live"]);

        let named = |name: &str| mode.find_variant(name).map(|v| v.name.as_str());
        assert_eq!(named("Prod"), Some("Prod"));
        assert_eq!(named("live"), Some("Prod"));
        assert_eq!(named("Live"), None);
        assert_eq!(named("Dev"), Some("Development"));
        assert_eq!(named("Internal"), None);
    }

    #[test]
    fn test_variant_fields_renamed_by_rename_all_fields_and_variant_rename_all() {
        // What serde itself reads: the enum's `rename_all_fields` renames the
        // fields of every variant that doesn't say otherwise, a variant's own
        // `rename_all` overrides it, a field's `rename` overrides both, and
        // the enum's `rename_all` renames only the variants.
        #[derive(serde::Deserialize)]
        #[serde(rename_all_fields = "camelCase", rename_all = "lowercase")]
        #[allow(dead_code)]
        enum Backend {
            Pg {
                host_name: String,
                #[serde(rename = "Port")]
                port_number: u16,
            },
            #[serde(rename_all(deserialize = "UPPERCASE"))]
            Redis { host_name: String },
        }
        let read = |json: &str| serde_json::from_str::<Backend>(json).is_ok();
        assert!(read(r#"{"pg": {"hostName": "h", "Port": 1}}"#));
        assert!(!read(r#"{"pg": {"host_name": "h", "Port": 1}}"#));
        assert!(read(r#"{"redis": {"HOST_NAME": "h"}}"#));
        assert!(!read(r#"{"redis": {"hostName": "h"}}"#));

        let mut analyzer = RustAnalyzer::new();
        analyzer
            .add_source_with_prefix(
                "crate",
                r#"
                #[derive(serde::Deserialize)]
                #[serde(rename_all_fields = "camelCase", rename_all = "lowercase")]
                pub enum Backend {
                    Pg { host_name: String, #[serde(rename = "Port")] port_number: u16 },
                    #[serde(rename_all(deserialize = "UPPERCASE"))]
                    Redis { host_name: String },
                }

                #[derive(serde::Deserialize)]
                pub enum Mode {
                    #[serde(rename_all = "camelCase")]
                    Fast { max_retries: u32 },
                    Slow { max_retries: u32 },
                }
                "#,
            )
            .unwrap();

        let names = |info: &TypeInfo, variant: &str| -> Vec<String> {
            let variant = info.find_variant(variant).unwrap();
            variant
                .effective_fields()
                .into_iter()
                .map(|(n, _)| n)
                .collect()
        };
        let backend = analyzer.get_type_info("crate::Backend").unwrap();
        assert_eq!(names(backend, "pg"), ["hostName", "Port"]);
        assert_eq!(names(backend, "redis"), ["HOST_NAME"]);

        // Without `rename_all_fields`, only the variant that asks is renamed.
        let mode = analyzer.get_type_info("crate::Mode").unwrap();
        assert_eq!(names(mode, "Fast"), ["maxRetries"]);
        assert_eq!(names(mode, "Slow"), ["max_retries"]);

        // A document's field is looked up by the same names, and only those.
        let fast = mode.find_variant("Fast").unwrap();
        assert!(fast.field_written_as("maxRetries").is_some());
        assert!(fast.field_written_as("max_retries").is_none());
    }

    #[test]
    fn test_rename_all_matches_serde_json() {
        // Cross-check our rename_all implementation against serde itself.
        #[derive(serde::Serialize)]
        #[serde(rename_all = "camelCase")]
        struct CamelFields {
            max_connections: u32,
            single: bool,
        }

        let value = serde_json::to_value(CamelFields {
            max_connections: 1,
            single: true,
        })
        .unwrap();
        let object = value.as_object().unwrap();
        for rust_name in ["max_connections", "single"] {
            assert!(object.contains_key(&rename_all_field(rust_name, "camelCase")));
        }

        #[derive(serde::Serialize)]
        #[serde(rename_all = "kebab-case")]
        enum KebabModes {
            FastMode,
            SlowIoMode,
        }

        for (variant, rust_name) in [
            (KebabModes::FastMode, "FastMode"),
            (KebabModes::SlowIoMode, "SlowIoMode"),
        ] {
            let value = serde_json::to_value(variant).unwrap();
            assert_eq!(
                value.as_str().unwrap(),
                rename_all_variant(rust_name, "kebab-case")
            );
        }

        assert_eq!(
            rename_all_variant("FastMode", "SCREAMING_SNAKE_CASE"),
            "FAST_MODE"
        );
        assert_eq!(rename_all_field("max_size", "PascalCase"), "MaxSize");
        assert_eq!(
            rename_all_field("max_size", "SCREAMING-KEBAB-CASE"),
            "MAX-SIZE"
        );
    }
}
