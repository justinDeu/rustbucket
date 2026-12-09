//! A provider's client TLS: the certificate it presents to an endpoint that
//! requires mutual TLS, and a CA that endpoint's own certificate chains to
//! when it is not a public one. Both come from the provider entry's `tls`
//! table and are read when the driver is built.
//!
//! The clients use reqwest's default backend, native-tls, which trusts the
//! system's CA store. Its identity is a PEM certificate and a PKCS#8 key.

use crate::config::ProviderTls;
use crate::error::{ProviderError, ProviderErrorKind, error_chain};
use std::path::PathBuf;

/// The loaded material of a [`ProviderTls`].
#[derive(Clone, Default)]
pub struct ClientTls {
    identity: Option<reqwest::Identity>,
    roots: Vec<reqwest::Certificate>,
}

impl std::fmt::Debug for ClientTls {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ClientTls")
            .field("identity", &self.identity.is_some())
            .field("roots", &self.roots.len())
            .finish()
    }
}

impl ClientTls {
    /// Read the files `spec` names. An error names the provider, the field
    /// and the file, so the user can fix the entry.
    pub fn load(provider: &str, spec: &ProviderTls) -> Result<Self, ProviderError> {
        let fail = |field: &str, path: &str, why: String| {
            ProviderError::new(
                ProviderErrorKind::Fatal,
                format!("provider '{provider}': tls.{field} {path}: {why}"),
            )
        };
        let read = |field: &str, path: &str| {
            std::fs::read(expand(path).map_err(|why| fail(field, path, why))?)
                .map_err(|error| fail(field, path, error.to_string()))
        };
        let mut tls = Self::default();
        match (&spec.client_cert, &spec.client_key) {
            (None, None) => {}
            (Some(cert), Some(key)) => {
                let identity = reqwest::Identity::from_pkcs8_pem(
                    &read("client_cert", cert)?,
                    &read("client_key", key)?,
                )
                .map_err(|error| {
                    fail(
                        "client_key",
                        key,
                        format!(
                            "needs a PEM certificate and an unencrypted PKCS#8 key \
                             (`openssl pkcs8 -topk8 -nocrypt` converts one): {}",
                            error_chain(&error)
                        ),
                    )
                })?;
                tls.identity = Some(identity);
            }
            _ => {
                return Err(ProviderError::new(
                    ProviderErrorKind::Fatal,
                    format!(
                        "provider '{provider}': tls.client_cert and tls.client_key go together"
                    ),
                ));
            }
        }
        if let Some(ca) = &spec.ca_cert {
            let roots = reqwest::Certificate::from_pem_bundle(&read("ca_cert", ca)?)
                .map_err(|error| fail("ca_cert", ca, error_chain(&error)))?;
            if roots.is_empty() {
                return Err(fail("ca_cert", ca, "holds no certificate".into()));
            }
            tls.roots = roots;
        }
        // Build once here, so a key the TLS stack refuses is an error now
        // and never a panic when a driver builds its clients.
        tls.apply(reqwest::Client::builder())
            .build()
            .map_err(|error| {
                ProviderError::new(
                    ProviderErrorKind::Fatal,
                    format!("provider '{provider}': tls: {}", error_chain(&error)),
                )
            })?;
        Ok(tls)
    }

    /// `builder` with this certificate and these roots.
    pub fn apply(&self, mut builder: reqwest::ClientBuilder) -> reqwest::ClientBuilder {
        if let Some(identity) = &self.identity {
            builder = builder.identity(identity.clone());
        }
        for root in &self.roots {
            builder = builder.add_root_certificate(root.clone());
        }
        builder
    }
}

/// An absolute path, or one under the home directory as `~/...`. A relative
/// path would depend on where the daemon started.
fn expand(path: &str) -> Result<PathBuf, String> {
    if let Some(rest) = path.strip_prefix("~/") {
        let home = std::env::var_os("HOME").ok_or("HOME is not set")?;
        return Ok(PathBuf::from(home).join(rest));
    }
    let path = PathBuf::from(path);
    if path.is_absolute() {
        Ok(path)
    } else {
        Err("must be an absolute path or start with ~/".into())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn spec(cert: Option<&str>, key: Option<&str>, ca: Option<&str>) -> ProviderTls {
        ProviderTls {
            client_cert: cert.map(str::to_string),
            client_key: key.map(str::to_string),
            ca_cert: ca.map(str::to_string),
        }
    }

    fn error(spec: &ProviderTls) -> String {
        ClientTls::load("corp", spec).unwrap_err().message
    }

    #[test]
    fn an_empty_table_loads_nothing() {
        let tls = ClientTls::load("corp", &ProviderTls::default()).unwrap();
        assert!(tls.identity.is_none() && tls.roots.is_empty());
    }

    #[test]
    fn a_certificate_and_a_key_go_together() {
        for half in [
            spec(None, Some("/k.pem"), None),
            spec(Some("/c.pem"), None, None),
        ] {
            assert_eq!(
                error(&half),
                "provider 'corp': tls.client_cert and tls.client_key go together"
            );
        }
    }

    #[test]
    fn a_relative_path_is_refused() {
        assert_eq!(
            error(&spec(Some("certs/me.pem"), Some("/k.pem"), None)),
            "provider 'corp': tls.client_cert certs/me.pem: must be an absolute path or start with ~/"
        );
    }

    #[test]
    fn a_missing_file_names_the_field_and_the_path() {
        let dir = tempfile::tempdir().unwrap();
        let missing = dir.path().join("ca.pem").display().to_string();
        let message = error(&spec(None, None, Some(&missing)));
        assert!(
            message.starts_with(&format!("provider 'corp': tls.ca_cert {missing}: ")),
            "{message}"
        );
    }

    #[test]
    fn files_without_pem_blocks_are_refused() {
        let dir = tempfile::tempdir().unwrap();
        let junk = dir.path().join("junk.pem");
        std::fs::write(&junk, "not a certificate\n").unwrap();
        let junk = junk.display().to_string();
        let identity = error(&spec(Some(&junk), Some(&junk), None));
        assert!(
            identity.starts_with(&format!(
                "provider 'corp': tls.client_key {junk}: needs a PEM"
            )),
            "{identity}"
        );
        assert_eq!(
            error(&spec(None, None, Some(&junk))),
            format!("provider 'corp': tls.ca_cert {junk}: holds no certificate")
        );
    }
}
