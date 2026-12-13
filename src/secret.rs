//! Secret values in a RON document.
//!
//! A field declared as [`Secret<T>`] is written in the document in one of two
//! ways: as the plaintext it starts out as, or encrypted with a passphrase.
//!
//! ```ron
//! db_password: Plaintext("hunter2"),
//! api_token: Encrypted("YWdlLWVuY3J5cHRpb24ub3JnL3YxCi0+IHNjcnlwdCB..."),
//! ```
//!
//! The plaintext is always a string, whatever `T` is: it is parsed into `T`
//! with [`FromStr`]. The ciphertext is an [age](https://age-encryption.org)
//! file encrypted to the passphrase, in base64 on one line, so the stock
//! `age` CLI reads it too: `base64 -d | age --decrypt` asks for the
//! passphrase and prints the plaintext.
//!
//! [`encrypt`] and [`decrypt`] rewrite a whole document from one form to the
//! other, leaving everything else in it as it was written. They find secrets
//! by name, not by the type of the field, so `Plaintext` and `Encrypted` are
//! reserved: a tuple struct or variant of the application's own that has one
//! of these names and holds a single string is taken for a secret.
//!
//! roniker never looks for a passphrase itself. The application gets one
//! however it likes (a prompt, a file, a variable of its own) and hands it
//! over.
//!
//! # Reading a configuration
//!
//! [`Secret`] deserializes from `Plaintext(..)` only, so a document that may
//! hold encrypted secrets is decrypted before it is deserialized — with
//! [`crate::ron_options`], the way the language server reads it:
//!
//! ```
//! # fn passphrase() -> anyhow::Result<String> { unreachable!() }
//! # #[derive(serde::Deserialize)]
//! # struct Config { db_password: roniker::Secret }
//! # fn main() -> anyhow::Result<()> {
//! # let mut document = r#"Config(db_password: Plaintext("hunter2"))"#.to_string();
//! use roniker::secret;
//!
//! if secret::has_encrypted(&document) {
//!     document = secret::decrypt(&document, &passphrase()?)?.into_document();
//! }
//! let config: Config = roniker::ron_options().from_str(&document)?;
//! # assert_eq!(config.db_password.expose(), "hunter2");
//! # Ok(())
//! # }
//! ```
//!
//! # Editing a configuration
//!
//! An application with secrets in its configuration should have an `edit`
//! subcommand, which is how secrets get encrypted and how encrypted ones are
//! changed. It opens the configuration in `$EDITOR` with every secret in
//! plaintext, and writes it back with every secret encrypted:
//!
//! 1. Read the file. If it [`has_encrypted`] secrets, ask for the passphrase
//!    and [`decrypt`] it, which fails on the wrong passphrase.
//! 2. Write the decrypted document to a private temporary file and run the
//!    editor on it.
//! 3. Encrypt what the editor left behind with [`Decrypted::reencrypt`], which
//!    keeps the ciphertext of every secret that wasn't changed. A file that
//!    had no encrypted secrets to begin with has nothing to check a passphrase
//!    against, so ask for a new one (twice) and [`encrypt`] with it, if the
//!    document [`has_plaintext`] secrets at all.
//! 4. Replace the file with the result.
//!
//! `examples/secrets_lsp.rs` does all of this in its `edit` subcommand.

use std::fmt;
use std::io::{Read, Write};
use std::ops::Range;
use std::str::FromStr;

use age::secrecy::SecretString;
use base64::{Engine, prelude::BASE64_STANDARD};
use serde::{Deserialize, Deserializer, Serialize, Serializer, de};

/// A secret value, written in the document as `Plaintext("..")` or, once the
/// document has been through [`encrypt`], as `Encrypted("..")`.
///
/// See the [module documentation](self) for the format. Deserializing takes
/// the plaintext form only: [`decrypt`] the document first. Its `Debug` output
/// never shows the value, and serializing it writes a placeholder in place of
/// the value, so it can't be written back out in plaintext by accident.
#[derive(Clone, PartialEq, Eq, Default)]
pub struct Secret<T = String>(T);

impl<T> Secret<T> {
    /// Wraps a value.
    pub fn new(value: T) -> Self {
        Secret(value)
    }

    /// The value.
    pub fn expose(&self) -> &T {
        &self.0
    }

    /// Unwraps the value.
    pub fn into_inner(self) -> T {
        self.0
    }
}

impl<T> fmt::Debug for Secret<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Secret(<redacted>)")
    }
}

/// The two ways a [`Secret`] is written.
#[derive(Deserialize)]
#[serde(rename = "Secret")]
enum Written {
    Plaintext(String),
    Encrypted(de::IgnoredAny),
}

impl<'de, T> Deserialize<'de> for Secret<T>
where
    T: FromStr,
    T::Err: fmt::Display,
{
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        // Not the deserializer's own error, which may quote what it found:
        // a plaintext typed without its `Plaintext(..)`.
        let written = Written::deserialize(deserializer).map_err(|_| {
            de::Error::custom("expected a secret, written Plaintext(\"...\") or Encrypted(\"...\")")
        })?;
        match written {
            Written::Plaintext(plaintext) => plaintext
                .parse()
                .map(Secret)
                .map_err(|e| de::Error::custom(format_args!("invalid secret: {e}"))),
            Written::Encrypted(_) => Err(de::Error::custom(
                "secret is encrypted: decrypt the document with roniker::secret::decrypt before deserializing it",
            )),
        }
    }
}

/// What a [`Secret`] serializes its value as.
const REDACTED: &str = "<redacted>";

/// Writes `Encrypted("<redacted>")` whatever the value is, which doesn't
/// decrypt and so can't be mistaken for the secret when it is read back.
impl<T> Serialize for Secret<T> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_newtype_variant("Secret", 1, "Encrypted", REDACTED)
    }
}

/// Encrypts every `Plaintext("..")` in `document` with `passphrase`, and
/// returns the document with each of them written as `Encrypted("..")`.
///
/// Every secret in a document is encrypted with the same passphrase, so this
/// fails, encrypting nothing, unless `passphrase` decrypts the secrets the
/// document already holds encrypted. A document that holds none takes any
/// passphrase but an empty one.
pub fn encrypt(document: &str, passphrase: &str) -> anyhow::Result<String> {
    seal_document(document, &usable(passphrase)?, Vec::new())
}

/// Decrypts every `Encrypted("..")` in `document` with `passphrase`.
///
/// Fails, without a document to show for it, if any of them doesn't decrypt.
pub fn decrypt(document: &str, passphrase: &str) -> anyhow::Result<Decrypted> {
    let passphrase = usable(passphrase)?;
    let mut known = Vec::new();
    let mut decrypted = String::with_capacity(document.len());
    let mut copied = 0;
    for site in sites(document) {
        if site.form != Form::Encrypted {
            continue;
        }
        let plaintext = open(&site.value, &passphrase).map_err(|e| at(document, &site, e))?;
        decrypted.push_str(&document[copied..site.span.start]);
        decrypted.push_str("Plaintext(");
        decrypted.push_str(&ron::to_string(&plaintext)?);
        decrypted.push(')');
        copied = site.span.end;
        known.push(Known {
            plaintext,
            ciphertext: site.value,
        });
    }
    decrypted.push_str(&document[copied..]);
    Ok(Decrypted {
        document: decrypted,
        passphrase,
        known,
    })
}

/// Whether `document` holds an `Encrypted("..")`, and so takes a passphrase to
/// read.
pub fn has_encrypted(document: &str) -> bool {
    sites(document)
        .iter()
        .any(|site| site.form == Form::Encrypted)
}

/// Whether `document` holds a `Plaintext("..")`, which [`encrypt`] would
/// encrypt.
pub fn has_plaintext(document: &str) -> bool {
    sites(document)
        .iter()
        .any(|site| site.form == Form::Plaintext)
}

/// A document out of [`decrypt`], with every secret in plaintext.
#[derive(Clone)]
pub struct Decrypted {
    document: String,
    passphrase: SecretString,
    /// What each secret was decrypted from.
    known: Vec<Known>,
}

/// A secret as it was before [`decrypt`] and after.
#[derive(Clone)]
struct Known {
    plaintext: String,
    ciphertext: String,
}

impl Decrypted {
    /// The document, with every secret written as `Plaintext("..")`.
    pub fn document(&self) -> &str {
        &self.document
    }

    /// The document, with every secret written as `Plaintext("..")`.
    pub fn into_document(self) -> String {
        self.document
    }

    /// Encrypts `edited`, a copy of this document that has been changed, with
    /// the passphrase the document was decrypted with.
    ///
    /// A secret whose plaintext is one the document held is written as the
    /// ciphertext it was decrypted from, so that editing a document changes
    /// only the secrets that were edited. Like [`encrypt`], this fails if
    /// `edited` holds an encrypted secret the passphrase doesn't decrypt.
    pub fn reencrypt(&self, edited: &str) -> anyhow::Result<String> {
        seal_document(edited, &self.passphrase, self.known.clone())
    }
}

impl fmt::Debug for Decrypted {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Decrypted(<redacted>)")
    }
}

/// `passphrase`, unless it is empty.
fn usable(passphrase: &str) -> anyhow::Result<SecretString> {
    if passphrase.is_empty() {
        anyhow::bail!("the passphrase is empty");
    }
    Ok(SecretString::from(passphrase.to_owned()))
}

/// [`encrypt`], writing a plaintext that `known` has a ciphertext for as that
/// ciphertext. Each ciphertext is used once: two secrets that share a
/// plaintext don't end up visibly equal.
fn seal_document(
    document: &str,
    passphrase: &SecretString,
    mut known: Vec<Known>,
) -> anyhow::Result<String> {
    let sites = sites(document);

    // Before anything is encrypted, so that a wrong passphrase leaves no
    // secret behind that the right one doesn't decrypt.
    for site in sites.iter().filter(|site| site.form == Form::Encrypted) {
        // One of `known` is a ciphertext this passphrase already decrypted.
        if !known.iter().any(|known| known.ciphertext == site.value) {
            open(&site.value, passphrase).map_err(|e| at(document, site, e))?;
        }
    }

    let mut encrypted = String::with_capacity(document.len());
    let mut copied = 0;
    for site in sites.iter().filter(|site| site.form == Form::Plaintext) {
        let ciphertext = match known.iter().position(|k| k.plaintext == site.value) {
            Some(i) => known.swap_remove(i).ciphertext,
            None => seal(&site.value, passphrase).map_err(|e| at(document, site, e))?,
        };
        encrypted.push_str(&document[copied..site.span.start]);
        encrypted.push_str("Encrypted(\"");
        encrypted.push_str(&ciphertext);
        encrypted.push_str("\")");
        copied = site.span.end;
    }
    encrypted.push_str(&document[copied..]);
    Ok(encrypted)
}

/// `error`, with the line of `document` that `site` is on.
fn at(document: &str, site: &Site, error: anyhow::Error) -> anyhow::Error {
    let line = document[..site.span.start].matches('\n').count() + 1;
    anyhow::anyhow!("line {line}: {error}")
}

/// The scrypt work factor to encrypt with, or `None` for the one age picks: a
/// second or so of work on this machine, which every test that encrypts would
/// otherwise wait for.
fn work_factor() -> Option<u8> {
    cfg!(test).then_some(1)
}

/// Encrypts `plaintext` into the string an `Encrypted("..")` holds.
fn seal(plaintext: &str, passphrase: &SecretString) -> anyhow::Result<String> {
    let mut recipient = age::scrypt::Recipient::new(passphrase.clone());
    if let Some(log_n) = work_factor() {
        recipient.set_work_factor(log_n);
    }
    let encryptor =
        age::Encryptor::with_recipients(std::iter::once(&recipient as &dyn age::Recipient))?;
    let mut file = Vec::new();
    let mut writer = encryptor.wrap_output(&mut file)?;
    writer.write_all(plaintext.as_bytes())?;
    writer.finish()?;
    Ok(BASE64_STANDARD.encode(file))
}

/// Decrypts the string an `Encrypted("..")` holds.
fn open(ciphertext: &str, passphrase: &SecretString) -> anyhow::Result<String> {
    let file = decode(ciphertext)?;
    let identity = age::scrypt::Identity::new(passphrase.clone());
    let mut reader = header(&file)?
        .decrypt(std::iter::once(&identity as &dyn age::Identity))
        .map_err(|e| match e {
            age::DecryptError::ExcessiveWork { required, target } => {
                excessive_work(required, target)
            }
            e => anyhow::anyhow!("the passphrase doesn't decrypt this secret ({})", brief(e)),
        })?;
    let mut plaintext = String::new();
    reader
        .read_to_string(&mut plaintext)
        .map_err(|e| anyhow::anyhow!("failed to decrypt secret: {e}"))?;
    Ok(plaintext)
}

/// The error for a secret encrypted at scrypt work factor `required`, which
/// age refuses to decrypt on a machine where it would encrypt at `target`
/// (more than four above it, or more than 16 times a second of work).
///
/// age measures `target` by timing scrypt, and an unoptimized scrypt is some
/// 100 times slower, so a debug build refuses every secret a release build
/// encrypted. age's own message blames nothing in particular and ours would
/// otherwise blame the passphrase; this one says what happened instead.
/// Decrypting across debug and release builds is not supported.
fn excessive_work(required: u8, target: u8) -> anyhow::Error {
    let limit = target.saturating_add(4);
    let cause = if cfg!(debug_assertions) {
        "it was most likely encrypted by a release build, which this debug build \
         can't decrypt: use a release build"
    } else {
        "it was encrypted on a much faster machine"
    };
    anyhow::anyhow!(
        "this secret is encrypted at scrypt work factor {required}, above the \
         most this build accepts ({limit}); {cause}"
    )
}

/// The age file that `ciphertext` is the base64 of.
fn decode(ciphertext: &str) -> anyhow::Result<Vec<u8>> {
    BASE64_STANDARD
        .decode(ciphertext.trim())
        .map_err(|e| anyhow::anyhow!("invalid secret: not base64 ({e})"))
}

/// Reads the header of an age file, as far as age goes without a passphrase.
fn header(file: &[u8]) -> anyhow::Result<age::Decryptor<&[u8]>> {
    let decryptor = age::Decryptor::new_buffered(file)
        .map_err(|e| anyhow::anyhow!("invalid secret: {}", brief(e)))?;
    if !decryptor.is_scrypt() {
        anyhow::bail!("invalid secret: not encrypted with a passphrase");
    }
    Ok(decryptor)
}

/// The first line of an age error. age appends advice on a line of its own to
/// some of them.
fn brief(error: impl fmt::Display) -> String {
    let error = error.to_string();
    error.lines().next().unwrap_or_default().to_string()
}

/// What is wrong with the string written in an `Encrypted("..")`, as far as
/// can be told without the passphrase, or `None` when it is an age file
/// encrypted to one.
#[cfg(feature = "lsp")]
pub(crate) fn ciphertext_error(ciphertext: &str) -> Option<String> {
    let file = match decode(ciphertext) {
        Ok(file) => file,
        Err(e) => return Some(e.to_string()),
    };
    header(&file).err().map(|e| e.to_string())
}

/// The form a secret is written in.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Form {
    Plaintext,
    Encrypted,
}

/// A secret written in a document: `Plaintext("..")` or `Encrypted("..")`.
struct Site {
    form: Form,
    /// The whole of it, from the name to the closing parenthesis.
    span: Range<usize>,
    /// The string between the parentheses, unescaped.
    value: String,
}

/// Every secret written in `document`, in order.
///
/// A secret is one of the two names followed by parentheses that hold a
/// single string and nothing else, wherever it is written. The document is
/// read no further than it takes to tell: comments, strings and chars are
/// skipped the way RON lexes them, so a secret spelled out inside one is not
/// found, and nothing else is parsed, so one is found in a document that
/// doesn't parse yet.
fn sites(document: &str) -> Vec<Site> {
    let bytes = document.as_bytes();
    let mut sites = Vec::new();
    let mut i = 0;
    while i < bytes.len() {
        if let Some(end) = comment_end(bytes, i).or_else(|| quoted_end(bytes, i)) {
            i = end;
            continue;
        }
        if !(bytes[i].is_ascii_alphabetic() || bytes[i] == b'_') {
            i += 1;
            continue;
        }
        let start = i;
        while i < bytes.len() && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_') {
            i += 1;
        }
        let form = match &document[start..i] {
            "Plaintext" => Form::Plaintext,
            "Encrypted" => Form::Encrypted,
            // A raw string, whose contents are not looked into, or a raw
            // identifier (`r#type`), which is no name of ours.
            "r" | "br" => {
                i = raw_string_end(bytes, i).unwrap_or_else(|| {
                    let hashes = bytes[i..].iter().take_while(|&&b| b == b'#').count();
                    i + hashes
                });
                continue;
            }
            _ => continue,
        };
        if let Some((value, end)) = sole_string(document, i) {
            sites.push(Site {
                form,
                span: start..end,
                value,
            });
            i = end;
        }
    }
    sites
}

/// The string in the parentheses that open at or after `document[i]`, when a
/// single string is all they hold, and the index past the closing one.
fn sole_string(document: &str, i: usize) -> Option<(String, usize)> {
    let bytes = document.as_bytes();
    let open = skip_trivia(bytes, i);
    if bytes.get(open) != Some(&b'(') {
        return None;
    }
    let start = skip_trivia(bytes, open + 1);
    let end = match bytes.get(start)? {
        b'"' => quoted_end(bytes, start).filter(|&end| end <= bytes.len())?,
        b'r' => raw_string_end(bytes, start + 1)?,
        _ => return None,
    };
    let value = crate::ron_options()
        .from_str::<String>(&document[start..end])
        .ok()?;
    let mut close = skip_trivia(bytes, end);
    if bytes.get(close) == Some(&b',') {
        close = skip_trivia(bytes, close + 1);
    }
    (bytes.get(close) == Some(&b')')).then_some((value, close + 1))
}

/// The index of the first byte at or after `bytes[i]` that is neither
/// whitespace nor inside a comment.
fn skip_trivia(bytes: &[u8], mut i: usize) -> usize {
    loop {
        while bytes.get(i).is_some_and(u8::is_ascii_whitespace) {
            i += 1;
        }
        match comment_end(bytes, i) {
            Some(end) => i = end,
            None => return i,
        }
    }
}

/// The index past the comment that starts at `bytes[i]`, if one does. A
/// comment that is never closed runs to the end.
fn comment_end(bytes: &[u8], i: usize) -> Option<usize> {
    let rest = bytes.get(i..)?;
    if rest.starts_with(b"//") {
        let line = rest.iter().position(|&b| b == b'\n');
        return Some(line.map_or(bytes.len(), |newline| i + newline + 1));
    }
    if !rest.starts_with(b"/*") {
        return None;
    }
    // RON's block comments nest.
    let mut depth = 1;
    let mut j = i + 2;
    while j < bytes.len() && depth > 0 {
        if bytes[j..].starts_with(b"/*") {
            depth += 1;
            j += 2;
        } else if bytes[j..].starts_with(b"*/") {
            depth -= 1;
            j += 2;
        } else {
            j += 1;
        }
    }
    Some(j)
}

/// The index past the string or char literal that starts at `bytes[i]`, if
/// one does; past the end of `bytes` when it is never closed.
fn quoted_end(bytes: &[u8], i: usize) -> Option<usize> {
    let quote = *bytes.get(i).filter(|b| matches!(b, b'"' | b'\''))?;
    let mut j = i + 1;
    while j < bytes.len() && bytes[j] != quote {
        j += if bytes[j] == b'\\' { 2 } else { 1 };
    }
    Some(if j < bytes.len() {
        j + 1
    } else {
        bytes.len() + 1
    })
}

/// The index past the raw string whose `#`s and opening quote start at
/// `bytes[i]`, right after its `r`, if one does and is closed.
fn raw_string_end(bytes: &[u8], i: usize) -> Option<usize> {
    let hashes = bytes.get(i..)?.iter().take_while(|&&b| b == b'#').count();
    if bytes.get(i + hashes) != Some(&b'"') {
        return None;
    }
    let mut j = i + hashes + 1;
    while let Some(quote) = bytes[j..].iter().position(|&b| b == b'"') {
        let end = j + quote + 1 + hashes;
        if bytes
            .get(j + quote + 1..end)
            .is_some_and(|closing| closing.iter().all(|&b| b == b'#'))
        {
            return Some(end);
        }
        j += quote + 1;
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    const PASSPHRASE: &str = "correct horse battery staple";

    #[derive(Debug, Deserialize)]
    struct Config {
        user: String,
        password: Secret,
        port: Secret<u16>,
    }

    const DOCUMENT: &str = r#"// Credentials
Config(
    user: "admin",
    password: Plaintext("hunter2"), // the password
    port: Plaintext("8080"),
)
"#;

    /// The strings written in the `Encrypted("..")`s of `document`.
    fn ciphertexts(document: &str) -> Vec<String> {
        sites(document)
            .into_iter()
            .filter(|site| site.form == Form::Encrypted)
            .map(|site| site.value)
            .collect()
    }

    #[test]
    fn a_plaintext_secret_deserializes() {
        let config: Config = crate::ron_options().from_str(DOCUMENT).unwrap();
        assert_eq!(config.user, "admin");
        assert_eq!(config.password.expose(), "hunter2");
        assert_eq!(*config.port.expose(), 8080);

        #[derive(Deserialize)]
        struct Wrapped {
            token: Option<Secret>,
            keys: Vec<Secret>,
        }
        let config: Wrapped = crate::ron_options()
            .from_str(r#"(token: Plaintext("a"), keys: [Plaintext("b"), Plaintext(r"c")])"#)
            .unwrap();
        assert_eq!(config.token.unwrap().expose(), "a");
        assert_eq!(config.keys.len(), 2);
    }

    #[test]
    fn encrypting_leaves_the_rest_of_the_document_alone() {
        let encrypted = encrypt(DOCUMENT, PASSPHRASE).unwrap();
        assert!(!encrypted.contains("hunter2"), "{encrypted}");
        assert!(!has_plaintext(&encrypted));
        assert!(has_encrypted(&encrypted));

        let [password, port] = &ciphertexts(&encrypted)[..] else {
            panic!("{encrypted}");
        };
        assert_eq!(
            encrypted,
            DOCUMENT
                .replace(
                    r#"Plaintext("hunter2")"#,
                    &format!(r#"Encrypted("{password}")"#)
                )
                .replace(r#"Plaintext("8080")"#, &format!(r#"Encrypted("{port}")"#))
        );
        // One line each, of base64 that opens the way every age file
        // encrypted to a passphrase does.
        for ciphertext in [password, port] {
            assert!(
                ciphertext.starts_with("YWdlLWVuY3J5cHRpb24ub3JnL3YxCi0+IHNjcnlwdC"),
                "{ciphertext}"
            );
            assert!(!ciphertext.contains(char::is_whitespace), "{ciphertext}");
        }
    }

    #[test]
    fn decrypting_gives_the_document_back() {
        let encrypted = encrypt(DOCUMENT, PASSPHRASE).unwrap();
        let decrypted = decrypt(&encrypted, PASSPHRASE).unwrap();
        assert_eq!(decrypted.document(), DOCUMENT);

        let config: Config = crate::ron_options().from_str(decrypted.document()).unwrap();
        assert_eq!(config.password.expose(), "hunter2");
        assert_eq!(*config.port.expose(), 8080);
        assert_eq!(format!("{decrypted:?}"), "Decrypted(<redacted>)");
    }

    #[test]
    fn a_plaintext_survives_whatever_it_holds() {
        for plaintext in [
            "",
            "a\"b\\c",
            "two\nlines\n",
            "tab\there",
            "ünïcödé ✓",
            "r#\"x\"#",
        ] {
            let document = format!("Plaintext({})", ron::to_string(plaintext).unwrap());
            let encrypted = encrypt(&document, PASSPHRASE).unwrap();
            assert!(has_encrypted(&encrypted), "{encrypted}");
            let decrypted = decrypt(&encrypted, PASSPHRASE).unwrap();
            let secret: Secret = crate::ron_options().from_str(decrypted.document()).unwrap();
            assert_eq!(secret.expose(), plaintext);
        }
    }

    #[test]
    fn an_encrypted_secret_does_not_deserialize() {
        let encrypted = encrypt(DOCUMENT, PASSPHRASE).unwrap();
        let err = crate::ron_options()
            .from_str::<Config>(&encrypted)
            .unwrap_err()
            .to_string();
        assert!(err.contains("secret is encrypted"), "{err}");
    }

    /// Every secret in a document shares its passphrase, so a new one is only
    /// encrypted with the passphrase that decrypts the ones already there.
    #[test]
    fn encrypting_takes_the_passphrase_of_the_secrets_already_there() {
        let encrypted = encrypt(DOCUMENT, PASSPHRASE).unwrap();
        let added = encrypted.replace("    user:", "    token: Plaintext(\"t0ken\"),\n    user:");

        let err = encrypt(&added, "another passphrase")
            .unwrap_err()
            .to_string();
        assert!(
            err.starts_with("line 5: the passphrase doesn't decrypt this secret"),
            "{err}"
        );

        let all = encrypt(&added, PASSPHRASE).unwrap();
        assert!(!has_plaintext(&all), "{all}");
        // The secrets already encrypted are left as they were.
        assert_eq!(ciphertexts(&all)[1..], ciphertexts(&encrypted)[..]);
        assert!(
            decrypt(&all, PASSPHRASE)
                .unwrap()
                .document()
                .contains(r#"token: Plaintext("t0ken")"#)
        );

        // With nothing to check it against, any passphrase will do.
        let other = encrypt(DOCUMENT, "another passphrase").unwrap();
        assert!(decrypt(&other, "another passphrase").is_ok());
        assert!(decrypt(&other, PASSPHRASE).is_err());
    }

    #[test]
    fn the_wrong_passphrase_decrypts_nothing() {
        let encrypted = encrypt(DOCUMENT, PASSPHRASE).unwrap();
        let err = decrypt(&encrypted, "wrong").unwrap_err().to_string();
        assert!(
            err.starts_with("line 4: the passphrase doesn't decrypt this secret"),
            "{err}"
        );
    }

    #[test]
    fn an_empty_passphrase_is_refused() {
        for err in [
            encrypt(DOCUMENT, "").unwrap_err(),
            decrypt(DOCUMENT, "").unwrap_err(),
        ] {
            assert_eq!(err.to_string(), "the passphrase is empty");
        }
    }

    /// What an `edit` subcommand does: only the secrets that were edited get
    /// a new ciphertext.
    #[test]
    fn reencrypting_keeps_the_ciphertext_of_an_unchanged_secret() {
        let encrypted = encrypt(DOCUMENT, PASSPHRASE).unwrap();
        let decrypted = decrypt(&encrypted, PASSPHRASE).unwrap();

        assert_eq!(
            decrypted.reencrypt(decrypted.document()).unwrap(),
            encrypted
        );

        let edited = decrypted
            .document()
            .replace("8080", "9090")
            .replace("    user:", "    token: Plaintext(\"hunter2\"),\n    user:");
        let saved = decrypted.reencrypt(&edited).unwrap();
        let before = ciphertexts(&encrypted);
        let after = ciphertexts(&saved);
        // `token` comes first and takes the ciphertext of the `hunter2` the
        // document held. `password` is the same plaintext again and gets a
        // ciphertext of its own, as does the changed `port`.
        assert_eq!(after.len(), 3);
        assert_eq!(after[0], before[0]);
        assert!(!before.contains(&after[1]) && !before.contains(&after[2]));

        let reopened = decrypt(&saved, PASSPHRASE).unwrap();
        assert_eq!(reopened.document(), edited);
    }

    #[test]
    fn reencrypting_checks_an_encrypted_secret_pasted_in() {
        let decrypted = decrypt(&encrypt(DOCUMENT, PASSPHRASE).unwrap(), PASSPHRASE).unwrap();
        let foreign = encrypt(r#"Plaintext("x")"#, "another passphrase").unwrap();
        let edited = format!("{}\n// {}\n{foreign}", decrypted.document(), foreign);
        let err = decrypted.reencrypt(&edited).unwrap_err().to_string();
        assert!(
            err.starts_with("line 9: the passphrase doesn't decrypt this secret"),
            "{err}"
        );
    }

    /// A work factor past what this build accepts — a release build's secret
    /// opened by a debug build — is refused before scrypt runs, and is not
    /// the passphrase's fault.
    #[test]
    fn a_work_factor_past_the_bound_is_not_blamed_on_the_passphrase() {
        let encrypted = encrypt("Plaintext(\"x\")", PASSPHRASE).unwrap();
        let file = BASE64_STANDARD.decode(&ciphertexts(&encrypted)[0]).unwrap();
        // "age-encryption.org/v1\n-> scrypt <22 characters of salt> 1\n..."
        let factor = "age-encryption.org/v1\n-> scrypt ".len() + 22;
        assert_eq!(&file[factor..factor + 3], b" 1\n");
        // Far past what any machine accepts, which is four above the factor
        // that takes it a second. The MAC no longer matches, but age stops at
        // the work factor first.
        let raised = [&file[..factor], b" 40\n", &file[factor + 3..]].concat();
        let document = format!("Encrypted(\"{}\")", BASE64_STANDARD.encode(raised));
        let err = decrypt(&document, PASSPHRASE).unwrap_err().to_string();
        assert!(
            err.starts_with(
                "line 1: this secret is encrypted at scrypt work factor 40, \
                 above the most this build accepts ("
            ),
            "{err}"
        );
        assert!(!err.contains("passphrase"), "{err}");
        if cfg!(debug_assertions) {
            assert!(
                err.ends_with("this debug build can't decrypt: use a release build"),
                "{err}"
            );
        }
    }

    #[test]
    fn a_ciphertext_that_is_no_age_file_is_an_error() {
        for (value, expected) in [
            ("not base64!", "invalid secret: not base64"),
            ("aGVsbG8gd29ybGQ=", "invalid secret: "),
        ] {
            let document = format!("Encrypted(\"{value}\")");
            for err in [
                decrypt(&document, PASSPHRASE).unwrap_err(),
                encrypt(&document, PASSPHRASE).unwrap_err(),
            ] {
                let err = err.to_string();
                assert!(err.starts_with(&format!("line 1: {expected}")), "{err}");
            }
        }
    }

    #[test]
    fn secrets_are_found_by_name_wherever_they_are_written() {
        let found = |document: &str| -> Vec<(Form, String)> {
            sites(document)
                .into_iter()
                .map(|site| (site.form, site.value))
                .collect()
        };
        let plaintext = |value: &str| (Form::Plaintext, value.to_string());

        assert_eq!(
            found(
                r##"[
                    Some(Plaintext("a")),
                    Plaintext ( /* why */ "b" , ),
                    {"k": Plaintext(r#"c "quoted""#)},
                    Encrypted("d"),
                    Plaintext(
                        "e" // last
                    ),
                ]"##
            ),
            vec![
                plaintext("a"),
                plaintext("b"),
                plaintext("c \"quoted\""),
                (Form::Encrypted, "d".to_string()),
                plaintext("e"),
            ]
        );

        // Not a secret: another name, another shape, or text that only
        // spells one out.
        for document in [
            r#"plaintext("a")"#,
            r#"MyPlaintext("a")"#,
            r#"Plaintexts("a")"#,
            r#"Plaintext"#,
            r#"Plaintext: "a""#,
            r#"Plaintext()"#,
            r#"Plaintext(8080)"#,
            r#"Plaintext(b"a")"#,
            r#"Plaintext("a", "b")"#,
            r#"Plaintext(value: "a")"#,
            r#"Plaintext("a""#,
            r#"Plaintext("a"#,
            r#"// Plaintext("a")"#,
            r#"/* /* */ Plaintext("a") */"#,
            r#""Plaintext(\"a\")""#,
            r##"r#"Plaintext("a")"#"##,
            r##"br#"Plaintext("a")"#"##,
            r#"'"' Plaintext 'x' ("a"#,
            r#"r#Plaintext"#,
        ] {
            assert!(found(document).is_empty(), "{document}");
        }

        // A raw identifier or a char next to one doesn't hide it.
        assert_eq!(
            found(r#"(r#type: '"', key: Plaintext("a"))"#),
            vec![plaintext("a")]
        );
    }

    #[test]
    fn a_value_that_is_no_secret_is_refused_without_the_value() {
        for value in [
            "\"hunter2\"",
            "8080",
            "Plaintext(8080)",
            "Plaintext(true)",
            "Secret(\"hunter2\")",
            "Plaintext(\"hunter2\", \"x\")",
            "Plaintext()",
        ] {
            let err = crate::ron_options()
                .from_str::<Secret<u16>>(value)
                .unwrap_err()
                .to_string();
            assert!(err.contains("expected a secret"), "{value}: {err}");
            for plaintext in ["hunter2", "8080", "true"] {
                assert!(!err.contains(plaintext), "{value}: {err}");
            }
        }

        let err = crate::ron_options()
            .from_str::<Secret<u16>>("Plaintext(\"not a port\")")
            .unwrap_err()
            .to_string();
        assert!(err.contains("invalid secret"), "{err}");
        assert!(!err.contains("not a port"), "{err}");
    }

    #[test]
    fn the_value_is_never_written_back_out() {
        let secret = Secret::new("hunter2".to_string());
        assert_eq!(format!("{secret:?}"), "Secret(<redacted>)");

        let written = ron::to_string(&secret).unwrap();
        assert_eq!(written, "Encrypted(\"<redacted>\")");
        assert!(crate::ron_options().from_str::<Secret>(&written).is_err());
        assert!(decrypt(&written, PASSPHRASE).is_err());
    }
}
