// Example configuration types for the secrets_lsp example.
//
// This file demonstrates `Secret<T>`, a field whose value the document holds
// encrypted and the application gets decrypted.

use roniker::Secret;
use serde::Deserialize;

/// Credentials for a service, kept in the config file without leaking them.
///
/// This is the root configuration type that will be parsed by the LSP.
#[derive(Debug, Clone, Deserialize)]
pub struct SecretsConfig {
    /// The hostname to connect to.
    pub host: String,

    /// The API token, already encrypted.
    pub api_token: Secret<String>,

    /// The database password, still in plaintext.
    pub db_password: Secret<String>,
}
