//! Encrypted values in a RON document.
//!
//! A field declared as [`Secret<T>`] is written in the document as an
//! [age](https://age-encryption.org)-encrypted, ASCII-armored string:
//!
//! ```ron
//! password: Secret(r"-----BEGIN AGE ENCRYPTED FILE-----
//! YWdlLWVuY3J5cHRpb24ub3JnL3YxCi0+IFgyNTUxOSBC...
//! -----END AGE ENCRYPTED FILE-----"),
//! ```
//!
//! or as the bare string, `password: r"-----BEGIN AGE ...`, with or without
//! `ron`'s `unwrap_newtypes` extension. The name in front of the parentheses
//! isn't checked.
//!
//! The armor's lines may be indented to line up with the rest of the
//! document; whitespace around each of them is ignored.
//!
//! Deserializing it decrypts the string and parses the plaintext into `T`
//! with [`FromStr`], so the application gets the plain value without
//! decrypting anything itself. The ciphertext is a regular age file, so the
//! stock `age`/`rage` CLI (or agenix) decrypts it too:
//! `age --decrypt -i key.txt` prints the plaintext, with no quotes around it.
//!
//! The identities that decrypt it come, in order of preference, from:
//!
//! 1. an [`Identities::scope`] the deserialization runs in,
//! 2. the `RONIKER_IDENTITY` environment variable, holding the identities
//!    themselves (the contents of an age identity file, or an unencrypted SSH
//!    private key),
//! 3. the `RONIKER_IDENTITY_FILE` environment variable, holding the path of
//!    such a file.
//!
//! When none of them is set, deserializing a `Secret` fails.
//!
//! [`encrypt`] produces the ciphertext for a plaintext and a list of
//! recipients.

use std::cell::RefCell;
use std::fmt;
use std::io::{self, BufRead, Read, Write};
use std::marker::PhantomData;
use std::path::Path;
use std::str::FromStr;
use std::sync::Arc;

use age::armor::{ArmoredReader, ArmoredWriter, Format};
use serde::de::{self, Deserialize, DeserializeSeed, Deserializer, Visitor};

/// The environment variable holding the identities that decrypt a [`Secret`].
pub const IDENTITY_VAR: &str = "RONIKER_IDENTITY";

/// The environment variable holding the path of a file of identities that
/// decrypt a [`Secret`].
pub const IDENTITY_FILE_VAR: &str = "RONIKER_IDENTITY_FILE";

/// A value that the document holds encrypted, decrypted on deserialization.
///
/// See the [module documentation](self) for the format and where the
/// decryption key comes from. Its `Debug` output never shows the value, and it
/// deliberately doesn't implement `Serialize`, so it can't be written back out
/// in plaintext by accident.
#[derive(Clone, PartialEq, Eq, Default)]
pub struct Secret<T = String>(T);

impl<T> Secret<T> {
    /// Wraps an already decrypted value.
    pub fn new(value: T) -> Self {
        Secret(value)
    }

    /// The decrypted value.
    pub fn expose(&self) -> &T {
        &self.0
    }

    /// Unwraps the decrypted value.
    pub fn into_inner(self) -> T {
        self.0
    }
}

impl<T> fmt::Debug for Secret<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Secret(<redacted>)")
    }
}

impl<'de, T> Deserialize<'de> for Secret<T>
where
    T: FromStr,
    T::Err: fmt::Display,
{
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        // Not `deserialize_newtype_struct`: `ron` would then take only one of
        // `Secret(r"...")` and the bare `r"..."`, depending on whether the
        // document enables `unwrap_newtypes`, while the language server accepts
        // (and *Encrypt secret* writes) either in any document. Read as any
        // value, the wrapped spelling comes back as a one-element sequence and
        // the bare one as a string.
        deserializer.deserialize_any(SecretVisitor(PhantomData))
    }
}

/// Refuses a number, a `bool` or a byte string where a [`Secret`]'s string
/// belongs, without the value, which serde's own "invalid type" error would
/// spell out in full.
///
/// A number or a `bool` is a plaintext nobody encrypted yet, the same as a
/// string without the armor, and the language server flags the two alike as
/// `plaintext-secret`. It is reported as one.
macro_rules! refuse_without_the_value {
    ($value:ty) => {
        fn visit_bool<E: de::Error>(self, _: bool) -> Result<$value, E> {
            Err(E::custom(NotEncrypted))
        }

        fn visit_i64<E: de::Error>(self, _: i64) -> Result<$value, E> {
            Err(E::custom(NotEncrypted))
        }

        fn visit_i128<E: de::Error>(self, _: i128) -> Result<$value, E> {
            Err(E::custom(NotEncrypted))
        }

        fn visit_u64<E: de::Error>(self, _: u64) -> Result<$value, E> {
            Err(E::custom(NotEncrypted))
        }

        fn visit_u128<E: de::Error>(self, _: u128) -> Result<$value, E> {
            Err(E::custom(NotEncrypted))
        }

        fn visit_f64<E: de::Error>(self, _: f64) -> Result<$value, E> {
            Err(E::custom(NotEncrypted))
        }

        // Not a plaintext the language server knows (it reports a byte string
        // as the wrong shape), but serde's default error would print the
        // bytes all the same. `visit_borrowed_bytes` and `visit_byte_buf`
        // forward here.
        fn visit_bytes<E: de::Error>(self, _: &[u8]) -> Result<$value, E> {
            Err(E::invalid_type(
                de::Unexpected::Other("a byte string"),
                &self,
            ))
        }
    };
}

struct SecretVisitor<T>(PhantomData<T>);

impl<'de, T> Visitor<'de> for SecretVisitor<T>
where
    T: FromStr,
    T::Err: fmt::Display,
{
    type Value = Secret<T>;

    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("an age-encrypted, armored string")
    }

    refuse_without_the_value!(Secret<T>);

    fn visit_newtype_struct<D: Deserializer<'de>>(self, d: D) -> Result<Self::Value, D::Error> {
        let ciphertext = Ciphertext.deserialize(d)?;
        self.visit_str(&ciphertext)
    }

    fn visit_seq<A: de::SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
        let ciphertext = seq
            .next_element_seed(Ciphertext)?
            .ok_or_else(|| de::Error::invalid_length(0, &self))?;
        if seq.next_element::<de::IgnoredAny>()?.is_some() {
            return Err(de::Error::invalid_length(2, &self));
        }
        self.visit_str(&ciphertext)
    }

    fn visit_str<E: de::Error>(self, ciphertext: &str) -> Result<Self::Value, E> {
        let plaintext = decrypt(ciphertext).map_err(E::custom)?;
        let plaintext = std::str::from_utf8(&plaintext)
            .map_err(|_| E::custom("decrypted secret is not valid UTF-8"))?;
        plaintext
            .parse()
            .map(Secret)
            .map_err(|e| E::custom(format_args!("invalid decrypted secret: {e}")))
    }
}

/// The one value inside `Secret(..)`: the ciphertext, read like the bare one.
struct Ciphertext;

impl<'de> DeserializeSeed<'de> for Ciphertext {
    type Value = String;

    fn deserialize<D: Deserializer<'de>>(self, deserializer: D) -> Result<String, D::Error> {
        deserializer.deserialize_any(self)
    }
}

impl<'de> Visitor<'de> for Ciphertext {
    type Value = String;

    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("an age-encrypted, armored string")
    }

    refuse_without_the_value!(String);

    fn visit_str<E: de::Error>(self, ciphertext: &str) -> Result<String, E> {
        Ok(ciphertext.to_owned())
    }
}

type BoxedIdentity = Box<dyn age::Identity + Send + Sync>;

/// A set of identities (private keys) that can decrypt a [`Secret`].
#[derive(Clone)]
pub struct Identities(Arc<Vec<BoxedIdentity>>);

thread_local! {
    static SCOPED: RefCell<Option<Identities>> = const { RefCell::new(None) };
}

impl Identities {
    /// Parses identities from the contents of an age identity file (one
    /// `AGE-SECRET-KEY-...` per line, `#` comments allowed) or from an
    /// unencrypted SSH private key.
    pub fn parse(text: &str) -> anyhow::Result<Self> {
        Self::from_reader(text.as_bytes(), "identity", None)
    }

    /// Reads identities from a file, in either of the formats [`Self::parse`]
    /// accepts.
    pub fn from_file(path: impl AsRef<Path>) -> anyhow::Result<Self> {
        let path = path.as_ref();
        let data = std::fs::read(path)
            .map_err(|e| anyhow::anyhow!("reading identity file {}: {e}", path.display()))?;
        let name = path.display().to_string();
        Self::from_reader(&data[..], &name, Some(name.clone()))
    }

    /// The identities named by the `RONIKER_IDENTITY` or
    /// `RONIKER_IDENTITY_FILE` environment variable, or `None` when neither is
    /// set.
    pub fn from_env() -> anyhow::Result<Option<Self>> {
        if let Some(text) = std::env::var_os(IDENTITY_VAR) {
            let text = text
                .into_string()
                .map_err(|_| anyhow::anyhow!("{IDENTITY_VAR} is not valid UTF-8"))?;
            // Named after the variable, so that an application failing at its
            // first `Secret` says which of the two it was given that is wrong.
            return Self::from_reader(text.as_bytes(), IDENTITY_VAR, None).map(Some);
        }
        if let Some(path) = std::env::var_os(IDENTITY_FILE_VAR) {
            return Self::from_file(path).map(Some);
        }
        Ok(None)
    }

    /// Reads identities from `data`, naming them `name` in every error: the
    /// path of the file they were read from, the variable they were taken
    /// from, or just "identity". `filename` is the path, for the SSH reader.
    fn from_reader(data: &[u8], name: &str, filename: Option<String>) -> anyhow::Result<Self> {
        let first_line = data
            .lines()
            .map_while(Result::ok)
            .find(|line| !line.trim().is_empty());
        let first_line = first_line.as_deref().map(str::trim).unwrap_or_default();

        // What `age -p -a` makes of an identity file, which the age CLI asks
        // the passphrase for. There is no one to ask here, and read as the SSH
        // key its armor looks like, it would only be "invalid".
        if first_line == ARMOR_BEGIN {
            anyhow::bail!(
                "{name} is a passphrase-protected age identity file, which can't be used to decrypt secrets: decrypt it with `age -d` first"
            );
        }

        let identities: Vec<BoxedIdentity> = if first_line.starts_with("-----BEGIN") {
            match age::ssh::Identity::from_buffer(data, filename)
                .map_err(|e| anyhow::anyhow!("{name}: {e}"))?
            {
                age::ssh::Identity::Unencrypted(key) => {
                    vec![Box::new(age::ssh::Identity::Unencrypted(key))]
                }
                age::ssh::Identity::Encrypted(_) => anyhow::bail!(
                    "{name} is a passphrase-protected SSH key, which can't be used to decrypt secrets"
                ),
                age::ssh::Identity::Unsupported(_) => {
                    anyhow::bail!("{name} is an SSH key of a type age doesn't support")
                }
            }
        } else {
            age::IdentityFile::from_buffer(data)
                .map_err(|e| anyhow::anyhow!("{name}: {e}"))?
                .into_identities()
                .map_err(|e| anyhow::anyhow!("{name}: {e}"))?
        };

        if identities.is_empty() {
            anyhow::bail!("{name} holds no identities");
        }
        Ok(Identities(Arc::new(identities)))
    }

    /// Runs `f` with these identities decrypting every [`Secret`] it
    /// deserializes on the current thread, in preference to the environment.
    pub fn scope<R>(&self, f: impl FnOnce() -> R) -> R {
        struct Restore(Option<Identities>);
        impl Drop for Restore {
            fn drop(&mut self) {
                SCOPED.with(|s| *s.borrow_mut() = self.0.take());
            }
        }

        let _restore = Restore(SCOPED.with(|s| s.borrow_mut().replace(self.clone())));
        f()
    }

    /// Decrypts an armored age ciphertext with these identities.
    ///
    /// Whitespace around each line of the armor is ignored, so a ciphertext
    /// indented to line up with the document around it still decrypts.
    pub fn decrypt(&self, ciphertext: &str) -> anyhow::Result<Vec<u8>> {
        let armor = armor(ciphertext)?;
        let decryptor = age::Decryptor::new_buffered(ArmoredReader::new(armor.as_bytes()))
            .map_err(|e| anyhow::anyhow!("invalid secret: {e}"))?;
        let mut reader = decryptor
            .decrypt(self.0.iter().map(|i| i.as_ref() as &dyn age::Identity))
            .map_err(|e| anyhow::anyhow!("failed to decrypt secret: {e}"))?;
        let mut plaintext = vec![];
        reader
            .read_to_end(&mut plaintext)
            .map_err(|e| anyhow::anyhow!("failed to decrypt secret: {e}"))?;
        Ok(plaintext)
    }
}

/// The armor as age's reader wants it: one line per line of the armor, with no
/// whitespace around any of them.
///
/// age refuses a line that isn't exactly 64 base64 characters, while a
/// multi-line string in a RON document picks up the indentation of the value
/// it sits in as soon as an editor re-indents the block, or the spaces an
/// editor leaves at the end of a line. None of it is part of the armor, whose
/// lines hold nothing but base64 and the begin and end markers.
pub(crate) fn unindent(ciphertext: &str) -> String {
    ciphertext
        .trim()
        .lines()
        .map(str::trim)
        .collect::<Vec<_>>()
        .join("\n")
}

/// The first line of an armored age ciphertext.
const ARMOR_BEGIN: &str = "-----BEGIN AGE ENCRYPTED FILE-----";

/// The armor of `ciphertext`, unindented, or an error when it isn't one.
///
/// A string that doesn't open with the armor's first line is a plaintext
/// nobody encrypted yet — the state the language server flags as
/// `plaintext-secret`. Handed to age as it is, it would be read as a binary
/// age file and refused as "failed to fill whole buffer", or not reach age at
/// all when no identity is set, which says nothing about what is wrong with
/// the document. The plaintext itself is left out of the error, which may
/// well end up in a log.
fn armor(ciphertext: &str) -> anyhow::Result<String> {
    let armor = unindent(ciphertext);
    if !armor.starts_with(ARMOR_BEGIN) {
        anyhow::bail!("{NotEncrypted}");
    }
    Ok(armor)
}

/// The error for a plaintext where a [`Secret`] belongs, which leaves the
/// plaintext out.
struct NotEncrypted;

impl fmt::Display for NotEncrypted {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "secret is not encrypted: a Secret holds an age-encrypted, armored string starting with {ARMOR_BEGIN}"
        )
    }
}

/// Decrypts an armored age ciphertext with the identities in scope, or else
/// those from the environment.
fn decrypt(ciphertext: &str) -> anyhow::Result<Vec<u8>> {
    // Before looking for identities, so that a plaintext is reported as one
    // whether or not the application was given any.
    armor(ciphertext)?;
    let identities = match SCOPED.with(|s| s.borrow().clone()) {
        Some(identities) => identities,
        None => Identities::from_env()?.ok_or_else(|| {
            anyhow::anyhow!(
                "no identity to decrypt the secret with: set {IDENTITY_VAR} or {IDENTITY_FILE_VAR}"
            )
        })?,
    };
    identities.decrypt(ciphertext)
}

/// Encrypts `plaintext` to every one of `recipients`, returning the armored
/// ciphertext a [`Secret`] is written as.
///
/// A recipient is an age public key (`age1...`, `age1pq1...`) or an SSH public
/// key (`ssh-ed25519 ...`, `ssh-rsa ...`). age refuses to mix post-quantum and
/// classic recipients in one file.
pub fn encrypt(plaintext: &[u8], recipients: &[&str]) -> anyhow::Result<String> {
    let recipients = recipients
        .iter()
        .map(|r| parse_recipient(r))
        .collect::<anyhow::Result<Vec<_>>>()?;
    if recipients.is_empty() {
        anyhow::bail!("a secret needs at least one recipient");
    }

    let encryptor = age::Encryptor::with_recipients(
        recipients.iter().map(|r| r.as_ref() as &dyn age::Recipient),
    )?;
    let mut armored = vec![];
    let mut writer = encryptor.wrap_output(ArmoredWriter::wrap_output(
        &mut armored,
        Format::AsciiArmor,
    )?)?;
    writer.write_all(plaintext)?;
    writer.finish().and_then(|armor| armor.finish())?;
    String::from_utf8(armored).map_err(|_| io::Error::other("armor is not UTF-8").into())
}

#[allow(deprecated)] // Classic and SSH recipients are deprecated for new keys, not removed.
fn parse_recipient(recipient: &str) -> anyhow::Result<Box<dyn age::Recipient + Send>> {
    let recipient = recipient.trim();
    if let Ok(r) = recipient.parse::<age::pq::Recipient>() {
        return Ok(Box::new(r));
    }
    if let Ok(r) = recipient.parse::<age::x25519::Recipient>() {
        return Ok(Box::new(r));
    }
    if let Ok(r) = recipient.parse::<age::ssh::Recipient>() {
        return Ok(Box::new(r));
    }
    anyhow::bail!("invalid recipient: {recipient}")
}

#[cfg(test)]
mod tests {
    use super::*;
    use age::secrecy::ExposeSecret;
    use serde::Deserialize;

    fn keypair() -> (Identities, String) {
        let identity = age::pq::Identity::generate();
        let recipient = identity.to_public().to_string();
        let identities = Identities::parse(identity.to_string().expose_secret()).unwrap();
        (identities, recipient)
    }

    #[derive(Debug, Deserialize)]
    struct Config {
        user: String,
        password: Secret,
        port: Secret<u16>,
    }

    fn document(password: &str, port: &str) -> String {
        format!(
            "Config(user: \"admin\", password: Secret(r\"{password}\"), port: Secret(r\"{port}\"))"
        )
    }

    #[test]
    fn round_trips_through_a_ron_document() {
        let (identities, recipient) = keypair();
        let password = encrypt(b"hunter2", &[&recipient]).unwrap();
        let port = encrypt(b"8080", &[&recipient]).unwrap();
        assert!(password.starts_with("-----BEGIN AGE ENCRYPTED FILE-----"));

        let config: Config = identities
            .scope(|| ron::from_str(&document(&password, &port)))
            .unwrap();
        assert_eq!(config.user, "admin");
        assert_eq!(config.password.expose(), "hunter2");
        assert_eq!(*config.port.expose(), 8080);
    }

    #[test]
    fn decrypts_a_ciphertext_indented_with_the_document() {
        let (identities, recipient) = keypair();
        let ciphertext = encrypt(b"hunter2", &[&recipient]).unwrap();
        // The armor lined up under the field it belongs to, as an editor
        // re-indenting the block leaves it, with CRLF line endings and a
        // stray space at the end of a line thrown in.
        let indented = ciphertext
            .lines()
            .enumerate()
            .map(|(i, line)| match i {
                0 => line.to_string(),
                1 => format!("        {line} "),
                _ => format!("        {line}"),
            })
            .collect::<Vec<_>>()
            .join("\r\n");
        let port = encrypt(b"8080", &[&recipient]).unwrap();
        let document = format!(
            "Config(\n    user: \"admin\",\n    password: Secret(r\"{indented}\"),\n    port: Secret(r\"{port}\"),\n)"
        );

        let config: Config = identities.scope(|| ron::from_str(&document)).unwrap();
        assert_eq!(config.password.expose(), "hunter2");
        assert_eq!(*config.port.expose(), 8080);
    }

    /// The server accepts the ciphertext with `Secret(..)` around it and
    /// without, and *Encrypt secret* keeps whichever the document used, so
    /// the application has to read both — whether or not the document enables
    /// `unwrap_newtypes`, which decides which of the two a newtype takes.
    #[test]
    fn reads_the_ciphertext_with_and_without_the_name() {
        let (identities, recipient) = keypair();
        let c = encrypt(b"hunter2", &[&recipient]).unwrap();

        for header in ["", "#![enable(unwrap_newtypes)]\n"] {
            for value in [
                format!("Secret(r\"{c}\")"),
                format!("(r\"{c}\")"),
                format!("r\"{c}\""),
            ] {
                let secret: Secret = identities
                    .scope(|| ron::from_str(&format!("{header}{value}")))
                    .unwrap_or_else(|e| panic!("{header}{value}: {e}"));
                assert_eq!(secret.expose(), "hunter2");
            }
        }

        #[derive(Deserialize)]
        struct Wrapped {
            token: Option<Secret>,
            keys: Vec<Secret>,
        }
        let config: Wrapped = identities
            .scope(|| {
                ron::from_str(&format!(
                    "(token: Some(r\"{c}\"), keys: [r\"{c}\", Secret(r\"{c}\")])"
                ))
            })
            .unwrap();
        assert_eq!(config.token.unwrap().expose(), "hunter2");
        assert_eq!(config.keys.len(), 2);
    }

    #[test]
    fn a_secret_holds_exactly_one_ciphertext() {
        let (identities, recipient) = keypair();
        let c = encrypt(b"hunter2", &[&recipient]).unwrap();
        for value in [
            "Secret()".to_string(),
            format!("Secret(r\"{c}\", \"x\")"),
            "Secret(text: \"x\")".to_string(),
            "42".to_string(),
        ] {
            let read = identities.scope(|| ron::from_str::<Secret>(&value));
            assert!(read.is_err(), "{value} was read as a secret");
        }
    }

    #[test]
    fn any_of_several_recipients_decrypts() {
        let (first, first_recipient) = keypair();
        let (second, second_recipient) = keypair();
        let ciphertext = encrypt(b"shared", &[&first_recipient, &second_recipient]).unwrap();

        for identities in [first, second] {
            assert_eq!(identities.decrypt(&ciphertext).unwrap(), b"shared");
        }
    }

    #[test]
    fn the_wrong_identity_is_an_error() {
        let (_, recipient) = keypair();
        let (wrong, _) = keypair();
        let ciphertext = encrypt(b"hunter2", &[&recipient]).unwrap();

        let err = wrong
            .scope(|| ron::from_str::<Config>(&document(&ciphertext, &ciphertext)))
            .unwrap_err();
        assert!(
            err.to_string().contains("failed to decrypt secret"),
            "{err}"
        );
    }

    /// A plaintext nobody encrypted yet is the commonest way to get a secret
    /// wrong, and it used to come back as age's "failed to fill whole buffer",
    /// or as "no identity to decrypt the secret with" when the application ran
    /// without one, neither of which says the value isn't encrypted.
    #[test]
    fn plaintext_is_not_accepted_as_a_secret() {
        const NOT_ENCRYPTED: &str = "secret is not encrypted";
        let (identities, _) = keypair();
        for value in [
            "Secret(\"hunter2\")",
            "\"hunter2\"",
            "Secret(\"  \")",
            "Secret(\"age-encryption.org/v1\")",
            "Secret(\"-----BEGIN AGE ENCRYPTED\")",
            // The language server flags these as `plaintext-secret` too, and
            // serde's own error would have spelled the value out.
            "8080",
            "Secret(8080)",
            "-8080",
            "Secret(-8080)",
            "8080.5",
            "Secret(8080.5)",
            "340282366920938463463374607431768211455",
            "true",
            "Secret(true)",
            "'h'",
            "Secret('h')",
        ] {
            let err = identities
                .scope(|| ron::from_str::<Secret>(value))
                .unwrap_err()
                .to_string();
            assert!(err.contains(NOT_ENCRYPTED), "{value}: {err}");
            for plaintext in ["hunter2", "8080", "3402823", "true"] {
                assert!(!err.contains(plaintext), "{value}: {err}");
            }
            if !value.contains('"') {
                // A number or a bool never reaches `decrypt`.
                continue;
            }

            assert!(
                identities
                    .decrypt(value)
                    .unwrap_err()
                    .to_string()
                    .contains(NOT_ENCRYPTED),
                "{value}"
            );
        }

        // A byte string is the wrong shape rather than a plaintext, but its
        // bytes stay out of the error all the same, in either spelling.
        for value in [
            "b\"hunter2\"",
            "br\"hunter2\"",
            "Secret(b\"hunter2\")",
            "Secret(br#\"hunter2\"#)",
        ] {
            let err = identities
                .scope(|| ron::from_str::<Secret>(value))
                .unwrap_err()
                .to_string();
            assert!(err.contains("byte string"), "{value}: {err}");
            assert!(!err.contains("hunter2"), "{value}: {err}");
        }

        // With no identity in scope or in the environment, a plaintext is
        // still reported as one rather than as a missing identity. Only when
        // neither variable is set in the environment the tests run in.
        if std::env::var_os(IDENTITY_VAR).is_none() && std::env::var_os(IDENTITY_FILE_VAR).is_none()
        {
            let err = ron::from_str::<Secret>("Secret(\"hunter2\")").unwrap_err();
            assert!(err.to_string().contains(NOT_ENCRYPTED), "{err}");
        }
    }

    /// A truncated armor is not a plaintext: it is still handed to age, whose
    /// reason is the one reported.
    #[test]
    fn a_broken_armor_is_reported_by_age() {
        let (identities, recipient) = keypair();
        let ciphertext = encrypt(b"hunter2", &[&recipient]).unwrap();
        let truncated: String = ciphertext.lines().take(2).collect::<Vec<_>>().join("\n");
        let err = identities.decrypt(&truncated).unwrap_err().to_string();
        assert!(err.starts_with("invalid secret: "), "{err}");
    }

    #[test]
    fn a_plaintext_that_does_not_parse_is_an_error() {
        let (identities, recipient) = keypair();
        let ciphertext = encrypt(b"not a port", &[&recipient]).unwrap();
        let err = identities
            .scope(|| ron::from_str::<Secret<u16>>(&format!("Secret(r\"{ciphertext}\")")))
            .unwrap_err();
        assert!(
            err.to_string().contains("invalid decrypted secret"),
            "{err}"
        );
    }

    #[test]
    fn the_scope_is_restored_afterwards() {
        let (outer, recipient) = keypair();
        let (inner, _) = keypair();
        let ciphertext = encrypt(b"hunter2", &[&recipient]).unwrap();
        let read = || ron::from_str::<Secret>(&format!("Secret(r\"{ciphertext}\")"));

        outer.scope(|| {
            assert!(inner.scope(read).is_err());
            assert_eq!(read().unwrap().expose(), "hunter2");
        });
    }

    #[test]
    fn decrypts_with_an_ssh_key() {
        // An unencrypted ed25519 key from age's own test suite.
        const SSH_KEY: &str = "-----BEGIN OPENSSH PRIVATE KEY-----
b3BlbnNzaC1rZXktdjEAAAAABG5vbmUAAAAEbm9uZQAAAAAAAAABAAAAMwAAAAtzc2gtZW
QyNTUxOQAAACB7Ci6nqZYaVvrjm8+XbzII89TsXzP111AflR7WeorBjQAAAJCfEwtqnxML
agAAAAtzc2gtZWQyNTUxOQAAACB7Ci6nqZYaVvrjm8+XbzII89TsXzP111AflR7WeorBjQ
AAAEADBJvjZT8X6JRJI8xVq/1aU8nMVgOtVnmdwqWwrSlXG3sKLqeplhpW+uObz5dvMgjz
1OxfM/XXUB+VHtZ6isGNAAAADHN0cjRkQGNhcmJvbgE=
-----END OPENSSH PRIVATE KEY-----";
        const SSH_PUB: &str =
            "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIHsKLqeplhpW+uObz5dvMgjz1OxfM/XXUB+VHtZ6isGN";

        let identities = Identities::parse(SSH_KEY).unwrap();
        let ciphertext = encrypt(b"hunter2", &[SSH_PUB]).unwrap();
        assert_eq!(identities.decrypt(&ciphertext).unwrap(), b"hunter2");
    }

    /// `age-keygen | age -p -a > key.age` is how age's own documentation keeps
    /// an identity file at rest. It can't be used without its passphrase,
    /// which nothing here can ask for, and it used to be read as an SSH key
    /// for opening with `-----BEGIN` and reported as an "invalid SSH
    /// identity", naming neither the file nor what is wrong with it.
    #[test]
    fn a_passphrase_protected_identity_file_is_named_as_such() {
        let identity = age::pq::Identity::generate();
        let mut armored = vec![];
        let encryptor = age::Encryptor::with_user_passphrase("passphrase".into());
        let mut writer = encryptor
            .wrap_output(ArmoredWriter::wrap_output(&mut armored, Format::AsciiArmor).unwrap())
            .unwrap();
        writer
            .write_all(identity.to_string().expose_secret().as_bytes())
            .unwrap();
        writer.finish().unwrap().finish().unwrap();

        let path = std::env::temp_dir().join(format!("roniker-key-{}.age", std::process::id()));
        std::fs::write(&path, &armored).unwrap();
        let err = Identities::from_file(&path).err().unwrap().to_string();
        std::fs::remove_file(&path).unwrap();
        assert_eq!(
            err,
            format!(
                "{} is a passphrase-protected age identity file, which can't be used to decrypt secrets: decrypt it with `age -d` first",
                path.display()
            )
        );
    }

    #[test]
    fn an_ssh_key_that_does_not_parse_names_where_it_came_from() {
        let err = Identities::parse("-----BEGIN OPENSSH PRIVATE KEY-----\nnot base64\n")
            .err()
            .unwrap()
            .to_string();
        assert!(err.starts_with("identity: "), "{err}");
    }

    /// The commonest way to get an identity file wrong — pointing at the
    /// wrong file, or one saved with a byte-order mark — used to come back as
    /// age's bare "identity file contains non-identity data on line 1", which
    /// names neither the file nor where the identities were looked for.
    #[test]
    fn an_identity_file_that_does_not_parse_names_where_it_came_from() {
        let path =
            std::env::temp_dir().join(format!("roniker-not-a-key-{}.txt", std::process::id()));
        let identity = age::pq::Identity::generate();
        std::fs::write(
            &path,
            format!("\u{feff}{}\n", identity.to_string().expose_secret()),
        )
        .unwrap();
        let err = Identities::from_file(&path).err().unwrap().to_string();
        std::fs::remove_file(&path).unwrap();
        assert_eq!(
            err,
            format!(
                "{}: identity file contains non-identity data on line 1",
                path.display()
            )
        );
    }

    /// Identities taken from `RONIKER_IDENTITY` are named after it, so an
    /// application that fails at its first `Secret` says which of the two
    /// variables holds the wrong thing.
    #[test]
    fn identities_from_the_environment_are_named_after_the_variable() {
        let err = |text: &str| {
            Identities::from_reader(text.as_bytes(), IDENTITY_VAR, None)
                .err()
                .unwrap()
                .to_string()
        };
        assert_eq!(
            err("AGE-SECRET-KEY-1 "),
            "RONIKER_IDENTITY: identity file contains non-identity data on line 1"
        );
        assert_eq!(err(""), "RONIKER_IDENTITY holds no identities");
    }

    #[test]
    fn debug_output_hides_the_value() {
        assert_eq!(
            format!("{:?}", Secret::new("hunter2")),
            "Secret(<redacted>)"
        );
    }
}
