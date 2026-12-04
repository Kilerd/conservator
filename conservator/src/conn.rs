//! 连接管理
//!
//! 提供基于 `deadpool-postgres` 的连接池管理

use crate::{Error, Executor};
use async_trait::async_trait;
use deadpool_postgres::{Config, Pool, Runtime};
use std::fmt;
use std::path::{Path, PathBuf};
use std::time::Duration;
use tokio_postgres::tls::{MakeTlsConnect, TlsConnect};
use tokio_postgres::{NoTls, Row, Socket, types::FromSql, types::ToSql};

/// SSL/TLS mode parsed from a PostgreSQL connection URL (`?sslmode=...`).
///
/// Semantics are aligned with PostgreSQL's `libpq`, except that omitting `sslmode` always uses
/// plaintext (`NoTls`) so enabling the `tls-rustls` Cargo feature is strictly additive and does
/// not alter existing connections.
///
/// | `sslmode` | `libpq` behavior | `conservator` (`tls-rustls` enabled) | `conservator` (default features) |
/// |---|---|---|---|
/// | *(omitted)* | `prefer` (try TLS, no verify, fallback to plaintext) | Plaintext (`NoTls`, purely additive) | Plaintext (`NoTls`) |
/// | `disable` | Plaintext only | Plaintext (`NoTls`) | Plaintext (`NoTls`) |
/// | `prefer` | Try TLS (no cert check); fallback to plaintext if server declines | Try TLS (no cert check); fallback to plaintext on server `'N'` | Plaintext (`NoTls`) |
/// | `require` | Require TLS (no cert check; acts as `verify-ca` when `sslrootcert` is set) | Require TLS (no cert check; acts as `verify-ca` when `sslrootcert` is set) | `Err(Error::Tls)` |
/// | `verify-ca` | Require TLS; verify certificate chain against CA (no hostname check) | Require TLS; verify cert chain against `sslrootcert` or `webpki-roots` (no hostname check) | `Err(Error::Tls)` |
/// | `verify-full` | Require TLS; verify certificate chain and hostname | Require TLS; verify cert chain and hostname against `sslrootcert` or `webpki-roots` | `Err(Error::Tls)` |
///
/// **Production recommendation:** Always use `sslmode=verify-full` (with `sslrootcert=/path/to/ca.pem`
/// for private CAs) in production to protect against man-in-the-middle attacks.
#[non_exhaustive]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SslMode {
    /// Do not use TLS (`sslmode=disable`).
    Disable,
    /// Attempt TLS without certificate verification and fall back to plaintext if the server
    /// declines TLS (`sslmode=prefer`).
    Prefer,
    /// Require TLS encryption without certificate verification (`sslmode=require`).
    ///
    /// Matching `libpq`, if `sslrootcert` is also provided in the URL, certificate chain
    /// verification (`verify-ca`) is enforced.
    Require,
    /// Require TLS and verify the server certificate chain against `sslrootcert` (or bundled
    /// `webpki-roots` when omitted), without verifying the server hostname (`sslmode=verify-ca`).
    VerifyCa,
    /// Require TLS with full certificate chain and hostname verification against `sslrootcert`
    /// (or bundled `webpki-roots` when omitted) (`sslmode=verify-full`).
    ///
    /// Recommended for production deployments.
    VerifyFull,
}

impl SslMode {
    /// Parse an `sslmode` query parameter value (case-insensitive).
    pub fn parse(value: &str) -> Result<Self, Error> {
        match value.to_ascii_lowercase().as_str() {
            "disable" => Ok(Self::Disable),
            "prefer" => Ok(Self::Prefer),
            "require" => Ok(Self::Require),
            "verify-ca" => Ok(Self::VerifyCa),
            "verify-full" => Ok(Self::VerifyFull),
            other => Err(Error::UrlParse(format!(
                "unsupported sslmode '{}': expected one of disable, prefer, require, verify-ca, verify-full",
                other
            ))),
        }
    }
}

impl From<SslMode> for deadpool_postgres::SslMode {
    fn from(mode: SslMode) -> Self {
        match mode {
            SslMode::Disable => deadpool_postgres::SslMode::Disable,
            SslMode::Prefer => deadpool_postgres::SslMode::Prefer,
            SslMode::Require | SslMode::VerifyCa | SslMode::VerifyFull => {
                deadpool_postgres::SslMode::Require
            }
        }
    }
}

#[cfg(feature = "tls-rustls")]
fn default_rustls_provider() -> std::sync::Arc<rustls::crypto::CryptoProvider> {
    // tokio-postgres-rustls 0.13 already depends on ring; keep ring to avoid pulling aws-lc-rs.
    #[allow(deprecated)]
    std::sync::Arc::new(rustls::crypto::ring::default_provider())
}

#[cfg(feature = "tls-rustls")]
fn load_root_cert_store(ssl_root_cert: Option<&Path>) -> Result<rustls::RootCertStore, Error> {
    if let Some(path) = ssl_root_cert {
        use rustls::pki_types::{CertificateDer, pem::PemObject};

        let mut root_store = rustls::RootCertStore::empty();
        let iter = CertificateDer::pem_file_iter(path).map_err(|e| {
            Error::Tls(format!(
                "failed to open sslrootcert '{}': {}",
                path.display(),
                e
            ))
        })?;
        let mut loaded = 0usize;
        for cert in iter {
            let cert = cert.map_err(|e| {
                Error::Tls(format!(
                    "failed to parse PEM certificate from sslrootcert '{}': {}",
                    path.display(),
                    e
                ))
            })?;
            root_store.add(cert).map_err(|e| {
                Error::Tls(format!(
                    "failed to add certificate from sslrootcert '{}': {}",
                    path.display(),
                    e
                ))
            })?;
            loaded += 1;
        }
        if loaded == 0 {
            return Err(Error::Tls(format!(
                "no PEM certificates found in sslrootcert '{}'",
                path.display()
            )));
        }
        Ok(root_store)
    } else {
        Ok(rustls::RootCertStore::from_iter(
            webpki_roots::TLS_SERVER_ROOTS.iter().cloned(),
        ))
    }
}

/// Server certificate verifier for `sslmode=prefer` and `sslmode=require` (without `sslrootcert`).
///
/// Encrypts the connection and verifies TLS handshake signatures, but skips CA and hostname
/// validation to match PostgreSQL `libpq` semantics.
#[cfg(feature = "tls-rustls")]
#[derive(Debug)]
struct NoCertificateVerification {
    provider: std::sync::Arc<rustls::crypto::CryptoProvider>,
}

#[cfg(feature = "tls-rustls")]
impl rustls::client::danger::ServerCertVerifier for NoCertificateVerification {
    fn verify_server_cert(
        &self,
        _end_entity: &rustls::pki_types::CertificateDer<'_>,
        _intermediates: &[rustls::pki_types::CertificateDer<'_>],
        _server_name: &rustls::pki_types::ServerName<'_>,
        _ocsp_response: &[u8],
        _now: rustls::pki_types::UnixTime,
    ) -> Result<rustls::client::danger::ServerCertVerified, rustls::Error> {
        Ok(rustls::client::danger::ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &rustls::pki_types::CertificateDer<'_>,
        dss: &rustls::DigitallySignedStruct,
    ) -> Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls12_signature(
            message,
            cert,
            dss,
            &self.provider.signature_verification_algorithms,
        )
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &rustls::pki_types::CertificateDer<'_>,
        dss: &rustls::DigitallySignedStruct,
    ) -> Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls13_signature(
            message,
            cert,
            dss,
            &self.provider.signature_verification_algorithms,
        )
    }

    fn supported_verify_schemes(&self) -> Vec<rustls::SignatureScheme> {
        self.provider
            .signature_verification_algorithms
            .supported_schemes()
    }
}

/// Server certificate verifier for `sslmode=verify-ca` (and `sslmode=require` with `sslrootcert`).
///
/// Delegates full certificate chain, validity, and signature verification to `WebPkiServerVerifier`
/// while ignoring only hostname mismatch errors.
#[cfg(feature = "tls-rustls")]
#[derive(Debug)]
struct CaOnlyServerCertVerifier {
    inner: std::sync::Arc<rustls::client::WebPkiServerVerifier>,
}

#[cfg(feature = "tls-rustls")]
impl rustls::client::danger::ServerCertVerifier for CaOnlyServerCertVerifier {
    fn verify_server_cert(
        &self,
        end_entity: &rustls::pki_types::CertificateDer<'_>,
        intermediates: &[rustls::pki_types::CertificateDer<'_>],
        server_name: &rustls::pki_types::ServerName<'_>,
        ocsp_response: &[u8],
        now: rustls::pki_types::UnixTime,
    ) -> Result<rustls::client::danger::ServerCertVerified, rustls::Error> {
        match self.inner.verify_server_cert(
            end_entity,
            intermediates,
            server_name,
            ocsp_response,
            now,
        ) {
            Ok(verified) => Ok(verified),
            Err(rustls::Error::InvalidCertificate(
                rustls::CertificateError::NotValidForName
                | rustls::CertificateError::NotValidForNameContext { .. },
            )) => Ok(rustls::client::danger::ServerCertVerified::assertion()),
            Err(err) => Err(err),
        }
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &rustls::pki_types::CertificateDer<'_>,
        dss: &rustls::DigitallySignedStruct,
    ) -> Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        self.inner.verify_tls12_signature(message, cert, dss)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &rustls::pki_types::CertificateDer<'_>,
        dss: &rustls::DigitallySignedStruct,
    ) -> Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        self.inner.verify_tls13_signature(message, cert, dss)
    }

    fn supported_verify_schemes(&self) -> Vec<rustls::SignatureScheme> {
        self.inner.supported_verify_schemes()
    }
}

#[cfg(feature = "tls-rustls")]
fn build_rustls_no_verify_connector() -> Result<tokio_postgres_rustls::MakeRustlsConnect, Error> {
    use std::sync::Arc;

    let provider = default_rustls_provider();
    let verifier = Arc::new(NoCertificateVerification {
        provider: Arc::clone(&provider),
    });
    let tls_config = rustls::ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .map_err(|e| Error::Tls(e.to_string()))?
        .dangerous()
        .with_custom_certificate_verifier(verifier)
        .with_no_client_auth();

    Ok(tokio_postgres_rustls::MakeRustlsConnect::new(tls_config))
}

#[cfg(feature = "tls-rustls")]
fn build_rustls_verify_ca_connector(
    ssl_root_cert: Option<&Path>,
) -> Result<tokio_postgres_rustls::MakeRustlsConnect, Error> {
    use std::sync::Arc;

    let root_store = load_root_cert_store(ssl_root_cert)?;
    let provider = default_rustls_provider();
    let webpki_verifier = rustls::client::WebPkiServerVerifier::builder_with_provider(
        Arc::new(root_store),
        Arc::clone(&provider),
    )
    .build()
    .map_err(|e| Error::Tls(e.to_string()))?;
    let verifier = Arc::new(CaOnlyServerCertVerifier {
        inner: webpki_verifier,
    });
    let tls_config = rustls::ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .map_err(|e| Error::Tls(e.to_string()))?
        .dangerous()
        .with_custom_certificate_verifier(verifier)
        .with_no_client_auth();

    Ok(tokio_postgres_rustls::MakeRustlsConnect::new(tls_config))
}

#[cfg(feature = "tls-rustls")]
fn build_rustls_verify_full_connector(
    ssl_root_cert: Option<&Path>,
) -> Result<tokio_postgres_rustls::MakeRustlsConnect, Error> {
    let root_store = load_root_cert_store(ssl_root_cert)?;
    let provider = default_rustls_provider();
    let tls_config = rustls::ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .map_err(|e| Error::Tls(e.to_string()))?
        .with_root_certificates(root_store)
        .with_no_client_auth();

    Ok(tokio_postgres_rustls::MakeRustlsConnect::new(tls_config))
}

#[derive(Debug)]
struct ParsedUrlConfig {
    config: Config,
    ssl_mode: Option<SslMode>,
    ssl_root_cert: Option<PathBuf>,
}

fn parse_url_to_config(url: &str) -> Result<ParsedUrlConfig, Error> {
    let parsed_url = url::Url::parse(url).map_err(|e| Error::UrlParse(e.to_string()))?;

    let mut config = Config::new();

    if let Some(host) = parsed_url.host_str() {
        config.host = Some(host.to_string());
    }
    if let Some(port) = parsed_url.port() {
        config.port = Some(port);
    }

    if !parsed_url.username().is_empty() {
        config.user = Some(parsed_url.username().to_string());
    }
    if let Some(password) = parsed_url.password() {
        config.password = Some(password.to_string());
    }

    let path = parsed_url.path().trim_start_matches('/');
    if !path.is_empty() {
        config.dbname = Some(path.to_string());
    }

    let mut parsed_ssl_mode: Option<SslMode> = None;
    let mut ssl_root_cert: Option<PathBuf> = None;

    for (key, value) in parsed_url.query_pairs() {
        match key.as_ref() {
            "sslmode" => {
                let mode = SslMode::parse(value.as_ref())?;
                parsed_ssl_mode = Some(mode);
                config.ssl_mode = Some(mode.into());
            }
            "sslrootcert" => {
                if value.is_empty() {
                    return Err(Error::UrlParse("sslrootcert must not be empty".to_string()));
                }
                ssl_root_cert = Some(PathBuf::from(value.as_ref()));
            }
            "sslcert" | "sslkey" | "sslpassword" => {
                return Err(Error::UrlParse(format!(
                    "query parameter '{}' is not supported by from_url; pass a custom TLS \
                     connector via `from_url_with_tls` or `from_config_with_tls`",
                    key
                )));
            }
            "application_name" => {
                if !value.is_empty() {
                    config.application_name = Some(value.into_owned());
                }
            }
            "connect_timeout" => {
                let secs = value.parse::<u64>().map_err(|_| {
                    Error::UrlParse(format!(
                        "invalid connect_timeout '{}': expected non-negative integer seconds",
                        value
                    ))
                })?;
                if secs > 0 {
                    config.connect_timeout = Some(Duration::from_secs(secs));
                } else {
                    // Matching libpq and tokio-postgres, connect_timeout=0 disables timeout.
                    config.connect_timeout = None;
                }
            }
            _ => {}
        }
    }

    Ok(ParsedUrlConfig {
        config,
        ssl_mode: parsed_ssl_mode,
        ssl_root_cert,
    })
}

/// Quote a PostgreSQL identifier safely (`"` escaped as `""`).
///
/// Rejects empty identifiers and identifiers containing NUL bytes (`\0`).
pub(crate) fn quote_pg_ident(ident: &str) -> Result<String, Error> {
    if ident.is_empty() {
        return Err(Error::InvalidQuery(
            "PostgreSQL identifier must not be empty".to_string(),
        ));
    }
    if ident.contains('\0') {
        return Err(Error::InvalidQuery(
            "PostgreSQL identifier must not contain NUL bytes".to_string(),
        ));
    }
    Ok(format!("\"{}\"", ident.replace('"', "\"\"")))
}

/// 连接池包装器
///
/// 提供便捷的方法来创建和管理 PostgreSQL 连接池。
/// `PooledConnection` 内部基于引用计数（`Arc`），可以低成本 `Clone` 并放入共享应用状态。
/// 其 `Debug` 实现仅输出连接池状态统计，不会打印连接串或密码。
#[derive(Clone)]
pub struct PooledConnection {
    pool: Pool,
}

impl fmt::Debug for PooledConnection {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let status = self.pool.status();
        f.debug_struct("PooledConnection")
            .field("size", &status.size)
            .field("available", &status.available)
            .field("waiting", &status.waiting)
            .field("max_size", &status.max_size)
            .finish()
    }
}

impl PooledConnection {
    /// Create a connection pool from a PostgreSQL connection URL.
    ///
    /// Supports query parameters:
    /// - `sslmode`: `disable`, `prefer`, `require`, `verify-ca`, or `verify-full`
    /// - `sslrootcert`: path to a PEM CA certificate bundle (used by `verify-ca`, `verify-full`,
    ///   and `require`; when omitted, bundled `webpki-roots` are used for `verify-ca` / `verify-full`)
    /// - `application_name`: PostgreSQL session application name
    /// - `connect_timeout`: connection timeout in seconds (`0` disables timeout, matching `libpq`)
    ///
    /// # TLS behavior (compared with `libpq`)
    ///
    /// | `sslmode` | `libpq` | `conservator` (`tls-rustls`) | `conservator` (default) |
    /// |---|---|---|---|
    /// | *(omitted)* | `prefer` | Plaintext (`NoTls`, purely additive) | Plaintext (`NoTls`) |
    /// | `disable` | Plaintext | Plaintext (`NoTls`) | Plaintext (`NoTls`) |
    /// | `prefer` | TLS (no verify), fallback to plaintext | TLS (no verify), fallback on `'N'` | Plaintext (`NoTls`) |
    /// | `require` | TLS (no verify); `verify-ca` if `sslrootcert` set | TLS (no verify); `verify-ca` if `sslrootcert` set | `Err(Error::Tls)` |
    /// | `verify-ca` | TLS + CA chain check | TLS + CA chain check (`sslrootcert` or `webpki-roots`) | `Err(Error::Tls)` |
    /// | `verify-full` | TLS + CA chain + hostname check | TLS + CA chain + hostname check (`sslrootcert` or `webpki-roots`) | `Err(Error::Tls)` |
    ///
    /// **Production recommendation:** Always use `sslmode=verify-full` in production (adding
    /// `sslrootcert=/path/to/ca.pem` for private CAs). For client certificates (mTLS) or custom
    /// `rustls` configuration, use [`Self::from_url_with_tls`] or [`Self::from_config_with_tls`].
    ///
    /// # Example
    ///
    /// ```no_run
    /// use conservator::PooledConnection;
    ///
    /// # async fn example() -> Result<(), Box<dyn std::error::Error>> {
    /// let pool = PooledConnection::from_url(
    ///     "postgres://user:pass@localhost:5432/dbname?sslmode=verify-full",
    /// )?;
    /// let mut conn = pool.get().await?;
    /// # Ok(())
    /// # }
    /// ```
    pub fn from_url(url: &str) -> Result<Self, Error> {
        let parsed = parse_url_to_config(url)?;
        Self::create_pool_for_ssl_mode(
            parsed.config,
            parsed.ssl_mode,
            parsed.ssl_root_cert.as_deref(),
        )
    }

    /// Create a connection pool from a PostgreSQL connection URL and a custom TLS connector.
    ///
    /// Parses host, port, credentials, database name, `sslmode`, `application_name`, and
    /// `connect_timeout` from `url` and configures the pool with the provided `tls` connector.
    /// Certificate verification is controlled entirely by `tls` (any `sslrootcert` parameter in
    /// `url` is not loaded automatically by this method).
    ///
    /// When building a custom `rustls::ClientConfig`, prefer `ClientConfig::builder_with_provider`
    /// so applications with multiple crypto providers in their dependency graph do not panic.
    ///
    /// # Example
    ///
    /// ```no_run
    /// use conservator::PooledConnection;
    /// use tokio_postgres::NoTls;
    ///
    /// # fn example() -> Result<(), conservator::Error> {
    /// let pool = PooledConnection::from_url_with_tls(
    ///     "postgres://user:pass@localhost:5432/dbname?sslmode=disable",
    ///     NoTls,
    /// )?;
    /// # let _ = pool;
    /// # Ok(())
    /// # }
    /// ```
    pub fn from_url_with_tls<T>(url: &str, tls: T) -> Result<Self, Error>
    where
        T: MakeTlsConnect<Socket> + Clone + Sync + Send + 'static,
        T::Stream: Sync + Send,
        T::TlsConnect: Sync + Send,
        <T::TlsConnect as TlsConnect<Socket>>::Future: Send,
    {
        let parsed = parse_url_to_config(url)?;
        Self::from_config_with_tls(parsed.config, tls)
    }

    /// Create a connection pool from a `deadpool_postgres::Config`.
    ///
    /// Respects `config.ssl_mode`:
    /// - `None` and `Some(SslMode::Disable)` always use `NoTls` (enabling `tls-rustls` is purely
    ///   additive when `ssl_mode` is omitted).
    /// - With `tls-rustls` enabled, `Some(SslMode::Prefer)` and `Some(SslMode::Require)` use
    ///   `rustls` without certificate verification (matching `libpq`). Because
    ///   `deadpool_postgres::SslMode` has no `VerifyCa`/`VerifyFull` variants, use
    ///   [`Self::from_url`] (with `sslmode=verify-full`) or [`Self::from_config_with_tls`] for
    ///   verified TLS in production.
    /// - Without `tls-rustls`, `None`, `Disable`, and `Prefer` use `NoTls`, while `Require`
    ///   returns [`Error::Tls`].
    ///
    /// # Example
    ///
    /// ```no_run
    /// use conservator::PooledConnection;
    /// use deadpool_postgres::Config;
    ///
    /// # async fn example() -> Result<(), Box<dyn std::error::Error>> {
    /// let mut config = Config::new();
    /// config.host = Some("localhost".to_string());
    /// config.port = Some(5432);
    /// config.user = Some("postgres".to_string());
    /// config.password = Some("postgres".to_string());
    /// config.dbname = Some("mydb".to_string());
    /// config.pool = Some(deadpool_postgres::PoolConfig {
    ///     max_size: 20,
    ///     ..Default::default()
    /// });
    ///
    /// let pool = PooledConnection::from_config(config)?;
    /// # Ok(())
    /// # }
    /// ```
    pub fn from_config(config: Config) -> Result<Self, Error> {
        let ssl_mode = config.ssl_mode.map(|mode| match mode {
            deadpool_postgres::SslMode::Disable => SslMode::Disable,
            deadpool_postgres::SslMode::Prefer => SslMode::Prefer,
            deadpool_postgres::SslMode::Require => SslMode::Require,
            _ => SslMode::Require,
        });
        Self::create_pool_for_ssl_mode(config, ssl_mode, None)
    }

    /// Create a connection pool from a `deadpool_postgres::Config` and a custom TLS connector.
    ///
    /// Accepts any [`tokio_postgres::tls::MakeTlsConnect`] implementation, such as
    /// `tokio_postgres_rustls::MakeRustlsConnect` (for custom root CAs or mTLS) or
    /// `tokio_postgres::NoTls`.
    pub fn from_config_with_tls<T>(config: Config, tls: T) -> Result<Self, Error>
    where
        T: MakeTlsConnect<Socket> + Clone + Sync + Send + 'static,
        T::Stream: Sync + Send,
        T::TlsConnect: Sync + Send,
        <T::TlsConnect as TlsConnect<Socket>>::Future: Send,
    {
        let pool = config.create_pool(Some(Runtime::Tokio1), tls)?;
        Ok(Self { pool })
    }

    #[cfg(feature = "tls-rustls")]
    fn create_pool_for_ssl_mode(
        config: Config,
        ssl_mode: Option<SslMode>,
        ssl_root_cert: Option<&Path>,
    ) -> Result<Self, Error> {
        match (ssl_mode, ssl_root_cert) {
            (None, None) | (Some(SslMode::Disable), _) => Self::from_config_with_tls(config, NoTls),
            (None, Some(_)) => Err(Error::Tls(
                "sslrootcert requires an explicit sslmode (require, verify-ca, or verify-full)"
                    .to_string(),
            )),
            (Some(SslMode::Prefer), _) | (Some(SslMode::Require), None) => {
                let tls = build_rustls_no_verify_connector()?;
                Self::from_config_with_tls(config, tls)
            }
            (Some(SslMode::Require), Some(root_cert)) => {
                let tls = build_rustls_verify_ca_connector(Some(root_cert))?;
                Self::from_config_with_tls(config, tls)
            }
            (Some(SslMode::VerifyCa), root_cert) => {
                let tls = build_rustls_verify_ca_connector(root_cert)?;
                Self::from_config_with_tls(config, tls)
            }
            (Some(SslMode::VerifyFull), root_cert) => {
                let tls = build_rustls_verify_full_connector(root_cert)?;
                Self::from_config_with_tls(config, tls)
            }
        }
    }

    #[cfg(not(feature = "tls-rustls"))]
    fn create_pool_for_ssl_mode(
        config: Config,
        ssl_mode: Option<SslMode>,
        ssl_root_cert: Option<&Path>,
    ) -> Result<Self, Error> {
        match (ssl_mode, ssl_root_cert) {
            (None, None) | (Some(SslMode::Disable | SslMode::Prefer), _) => {
                Self::from_config_with_tls(config, NoTls)
            }
            (None, Some(_)) => Err(Error::Tls(
                "sslrootcert requires TLS support; enable the `tls-rustls` feature \
                 or use `from_url_with_tls` / `from_config_with_tls`"
                    .to_string(),
            )),
            (Some(SslMode::Require), _) => Err(Error::Tls(
                "sslmode=require requires TLS support; enable the `tls-rustls` feature \
                 or use `from_url_with_tls` / `from_config_with_tls`"
                    .to_string(),
            )),
            (Some(SslMode::VerifyCa), _) => Err(Error::Tls(
                "sslmode=verify-ca requires TLS support; enable the `tls-rustls` feature \
                 or use `from_url_with_tls` / `from_config_with_tls`"
                    .to_string(),
            )),
            (Some(SslMode::VerifyFull), _) => Err(Error::Tls(
                "sslmode=verify-full requires TLS support; enable the `tls-rustls` feature \
                 or use `from_url_with_tls` / `from_config_with_tls`"
                    .to_string(),
            )),
        }
    }

    /// 获取连接池的引用
    ///
    /// 用于直接访问底层的 `deadpool_postgres::Pool`。
    ///
    /// Note: The returned `deadpool_postgres::Pool`'s `Debug` implementation prints the
    /// configured PostgreSQL `user` and `host` (passwords are redacted). Format
    /// [`PooledConnection`] directly if you want user- and host-free debug output.
    pub fn pool(&self) -> &Pool {
        &self.pool
    }

    /// 获取一个连接
    ///
    /// 返回一个 `Connection`，连接在使用完毕后会自动归还到连接池
    ///
    /// # Example
    ///
    /// ```ignore
    /// use conservator::PooledConnection;
    ///
    /// # async fn example() -> Result<(), Box<dyn std::error::Error>> {
    /// let pool = PooledConnection::from_url("postgres://user:pass@localhost:5432/dbname")?;
    /// let mut conn = pool.get().await?;
    /// // conn 在 drop 时自动归还到连接池
    /// # Ok(())
    /// # }
    /// ```
    pub async fn get(&self) -> Result<Connection, Error> {
        let client = self.pool.get().await?;
        Ok(Connection { client })
    }
}

/// Exposes the underlying `deadpool_postgres::Pool`.
///
/// Note: `deadpool_postgres::Pool`'s `Debug` implementation prints the configured PostgreSQL
/// `user` and `host` (passwords are redacted).
impl AsRef<Pool> for PooledConnection {
    fn as_ref(&self) -> &Pool {
        &self.pool
    }
}

impl From<Pool> for PooledConnection {
    fn from(pool: Pool) -> Self {
        Self { pool }
    }
}

/// 数据库连接
///
/// 封装了从连接池获取的客户端连接
pub struct Connection {
    client: deadpool_postgres::Client,
}

impl fmt::Debug for Connection {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Connection")
            .field("closed", &self.client.is_closed())
            .finish()
    }
}

impl Connection {
    /// 开始事务
    ///
    /// 借用当前连接，返回一个带生命周期的事务
    ///
    /// # Example
    ///
    /// ```ignore
    /// use conservator::PooledConnection;
    ///
    /// # async fn example() -> Result<(), Box<dyn std::error::Error>> {
    /// let pool = PooledConnection::from_url("postgres://user:pass@localhost:5432/dbname")?;
    /// let mut conn = pool.get().await?;
    /// let tx = conn.begin().await?;
    /// // 执行事务操作...
    /// tx.commit().await?;
    /// # Ok(())
    /// # }
    /// ```
    pub async fn begin(&mut self) -> Result<Transaction<'_>, Error> {
        let tx = self.client.transaction().await?;
        Ok(Transaction { inner: tx })
    }

    /// 获取底层 client 引用
    pub fn client(&self) -> &deadpool_postgres::Client {
        &self.client
    }

    /// 获取底层 client 可变引用
    pub fn client_mut(&mut self) -> &mut deadpool_postgres::Client {
        &mut self.client
    }
}

/// 数据库事务
///
/// 封装了 PostgreSQL 事务，带有明确的生命周期
pub struct Transaction<'a> {
    inner: deadpool_postgres::Transaction<'a>,
}

impl fmt::Debug for Transaction<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Transaction").finish_non_exhaustive()
    }
}

impl<'a> Transaction<'a> {
    /// 提交事务
    pub async fn commit(self) -> Result<(), Error> {
        self.inner.commit().await.map_err(Error::from)
    }

    /// 回滚事务
    pub async fn rollback(self) -> Result<(), Error> {
        self.inner.rollback().await.map_err(Error::from)
    }

    /// 批量执行 SQL（用于迁移等场景）
    ///
    /// 一次执行多条 SQL 语句，语句之间用分号分隔。
    /// 不支持参数化查询。
    pub async fn batch_execute(&self, query: &str) -> Result<(), Error> {
        use std::ops::Deref;
        use tokio_postgres::GenericClient;
        let tx: &tokio_postgres::Transaction<'_> = self.inner.deref();
        GenericClient::batch_execute(tx, query)
            .await
            .map_err(Error::from)
    }

    /// Begin a nested transaction backed by an auto-named PostgreSQL `SAVEPOINT`.
    ///
    /// Committing the returned [`Transaction`] releases the savepoint; calling
    /// [`rollback`](Self::rollback) or dropping it without committing rolls back only
    /// the nested transaction while keeping the outer transaction active.
    ///
    /// If a statement inside the savepoint fails, call [`rollback`](Self::rollback)
    /// (or drop the savepoint) instead of [`commit`](Self::commit); committing an
    /// aborted savepoint fails with SQLSTATE `25P02` and leaves the outer transaction
    /// in an aborted state.
    pub async fn transaction(&mut self) -> Result<Transaction<'_>, Error> {
        let sp = self.inner.transaction().await?;
        Ok(Transaction { inner: sp })
    }

    /// Begin a nested transaction backed by a named PostgreSQL `SAVEPOINT`.
    ///
    /// `name` is quoted as a PostgreSQL identifier (wrapped in double quotes with any
    /// internal `"` doubled to `""`), so names containing spaces, reserved keywords,
    /// punctuation, semicolons, quotes, or Unicode are safe against SQL injection across
    /// `SAVEPOINT`, `RELEASE`, `ROLLBACK TO`, and `Drop`. Empty names and names
    /// containing NUL bytes (`\0`) return [`Error::InvalidQuery`].
    ///
    /// Committing the returned [`Transaction`] releases the savepoint; calling
    /// [`rollback`](Self::rollback) or dropping it without committing rolls back to
    /// the savepoint, keeping the outer transaction healthy.
    ///
    /// If a statement inside the savepoint fails, call [`rollback`](Self::rollback)
    /// (or drop the savepoint) instead of [`commit`](Self::commit); committing an
    /// aborted savepoint fails with SQLSTATE `25P02` and leaves the outer transaction
    /// in an aborted state.
    ///
    /// # Example
    ///
    /// ```no_run
    /// use conservator::PooledConnection;
    ///
    /// # async fn example(pool: &PooledConnection) -> Result<(), conservator::Error> {
    /// let mut conn = pool.get().await?;
    /// let mut tx = conn.begin().await?;
    /// {
    ///     let sp = tx.savepoint("optional step").await?;
    ///     sp.rollback().await?;
    /// }
    /// tx.commit().await?;
    /// # Ok(())
    /// # }
    /// ```
    pub async fn savepoint<I>(&mut self, name: I) -> Result<Transaction<'_>, Error>
    where
        I: Into<String>,
    {
        let raw_name = name.into();
        let quoted = quote_pg_ident(&raw_name)?;
        let sp = self.inner.savepoint(quoted).await?;
        Ok(Transaction { inner: sp })
    }

    /// 获取底层事务引用
    pub fn inner(&self) -> &deadpool_postgres::Transaction<'a> {
        &self.inner
    }

    /// Get a mutable reference to the underlying `deadpool_postgres::Transaction`.
    ///
    /// Note: calling `savepoint()` directly on the underlying `deadpool_postgres::Transaction`
    /// bypasses `conservator`'s savepoint identifier quoting and validation. Prefer
    /// [`Transaction::savepoint`] or [`Transaction::transaction`].
    pub fn inner_mut(&mut self) -> &mut deadpool_postgres::Transaction<'a> {
        &mut self.inner
    }
}

/// 为 `Connection` 实现 `Executor` trait
#[async_trait]
impl Executor for Connection {
    async fn execute(&self, query: &str, params: &[&(dyn ToSql + Sync)]) -> Result<u64, Error> {
        use std::ops::Deref;
        use tokio_postgres::GenericClient;
        let client: &tokio_postgres::Client = self.client.deref();
        let stmt = client.prepare(query).await?;
        GenericClient::execute(client, &stmt, params)
            .await
            .map_err(Error::from)
    }

    async fn query_one(&self, query: &str, params: &[&(dyn ToSql + Sync)]) -> Result<Row, Error> {
        use std::ops::Deref;
        use tokio_postgres::GenericClient;
        let client: &tokio_postgres::Client = self.client.deref();
        let stmt = client.prepare(query).await?;
        GenericClient::query_one(client, &stmt, params)
            .await
            .map_err(Error::from)
    }

    async fn query(&self, query: &str, params: &[&(dyn ToSql + Sync)]) -> Result<Vec<Row>, Error> {
        use std::ops::Deref;
        use tokio_postgres::GenericClient;
        let client: &tokio_postgres::Client = self.client.deref();
        let stmt = client.prepare(query).await?;
        GenericClient::query(client, &stmt, params)
            .await
            .map_err(Error::from)
    }

    async fn query_scalar<T>(&self, query: &str, params: &[&(dyn ToSql + Sync)]) -> Result<T, Error>
    where
        T: for<'r> FromSql<'r>,
    {
        let row = self.query_one(query, params).await?;
        row.try_get(0).map_err(Error::from)
    }

    async fn query_opt(
        &self,
        query: &str,
        params: &[&(dyn ToSql + Sync)],
    ) -> Result<Option<Row>, Error> {
        use std::ops::Deref;
        use tokio_postgres::GenericClient;
        let client: &tokio_postgres::Client = self.client.deref();
        let stmt = client.prepare(query).await?;
        let rows = GenericClient::query(client, &stmt, params).await?;
        crate::executor::handle_query_opt(client, query, params, rows).await
    }
}

/// 为 `Transaction` 实现 `Executor` trait
#[async_trait]
impl<'a> Executor for Transaction<'a> {
    async fn execute(&self, query: &str, params: &[&(dyn ToSql + Sync)]) -> Result<u64, Error> {
        use std::ops::Deref;
        use tokio_postgres::GenericClient;
        let tx: &tokio_postgres::Transaction<'_> = self.inner.deref();
        let stmt = tx.prepare(query).await?;
        GenericClient::execute(tx, &stmt, params)
            .await
            .map_err(Error::from)
    }

    async fn query_one(&self, query: &str, params: &[&(dyn ToSql + Sync)]) -> Result<Row, Error> {
        use std::ops::Deref;
        use tokio_postgres::GenericClient;
        let tx: &tokio_postgres::Transaction<'_> = self.inner.deref();
        let stmt = tx.prepare(query).await?;
        GenericClient::query_one(tx, &stmt, params)
            .await
            .map_err(Error::from)
    }

    async fn query(&self, query: &str, params: &[&(dyn ToSql + Sync)]) -> Result<Vec<Row>, Error> {
        use std::ops::Deref;
        use tokio_postgres::GenericClient;
        let tx: &tokio_postgres::Transaction<'_> = self.inner.deref();
        let stmt = tx.prepare(query).await?;
        GenericClient::query(tx, &stmt, params)
            .await
            .map_err(Error::from)
    }

    async fn query_scalar<T>(&self, query: &str, params: &[&(dyn ToSql + Sync)]) -> Result<T, Error>
    where
        T: for<'r> FromSql<'r>,
    {
        let row = self.query_one(query, params).await?;
        row.try_get(0).map_err(Error::from)
    }

    async fn query_opt(
        &self,
        query: &str,
        params: &[&(dyn ToSql + Sync)],
    ) -> Result<Option<Row>, Error> {
        use std::ops::Deref;
        use tokio_postgres::GenericClient;
        let tx: &tokio_postgres::Transaction<'_> = self.inner.deref();
        let stmt = tx.prepare(query).await?;
        let rows = GenericClient::query(tx, &stmt, params).await?;
        crate::executor::handle_query_opt(tx, query, params, rows).await
    }
}

/// 为 `PooledConnection` 实现 `Executor` trait
///
/// 每次调用都会从连接池获取一个新的连接。
#[async_trait]
impl Executor for PooledConnection {
    async fn execute(&self, query: &str, params: &[&(dyn ToSql + Sync)]) -> Result<u64, Error> {
        let conn = self.get().await?;
        Executor::execute(&conn, query, params).await
    }

    async fn query_one(&self, query: &str, params: &[&(dyn ToSql + Sync)]) -> Result<Row, Error> {
        let conn = self.get().await?;
        Executor::query_one(&conn, query, params).await
    }

    async fn query(&self, query: &str, params: &[&(dyn ToSql + Sync)]) -> Result<Vec<Row>, Error> {
        let conn = self.get().await?;
        Executor::query(&conn, query, params).await
    }

    async fn query_scalar<T>(&self, query: &str, params: &[&(dyn ToSql + Sync)]) -> Result<T, Error>
    where
        T: for<'r> FromSql<'r>,
    {
        let conn = self.get().await?;
        Executor::query_scalar(&conn, query, params).await
    }

    async fn query_opt(
        &self,
        query: &str,
        params: &[&(dyn ToSql + Sync)],
    ) -> Result<Option<Row>, Error> {
        let conn = self.get().await?;
        Executor::query_opt(&conn, query, params).await
    }
}

/// Generic blanket implementation for references to Executor types
///
/// This eliminates the need for separate implementations for `&PooledConnection`,
/// `&Connection`, and `&Transaction<'_>` by providing a single implementation
/// that forwards all calls to the referenced executor.
#[async_trait]
impl<T: Executor + ?Sized> Executor for &T {
    async fn execute(&self, query: &str, params: &[&(dyn ToSql + Sync)]) -> Result<u64, Error> {
        (*self).execute(query, params).await
    }

    async fn query_one(&self, query: &str, params: &[&(dyn ToSql + Sync)]) -> Result<Row, Error> {
        (*self).query_one(query, params).await
    }

    async fn query(&self, query: &str, params: &[&(dyn ToSql + Sync)]) -> Result<Vec<Row>, Error> {
        (*self).query(query, params).await
    }

    async fn query_scalar<T2>(
        &self,
        query: &str,
        params: &[&(dyn ToSql + Sync)],
    ) -> Result<T2, Error>
    where
        T2: for<'r> FromSql<'r>,
    {
        (*self).query_scalar(query, params).await
    }

    async fn query_opt(
        &self,
        query: &str,
        params: &[&(dyn ToSql + Sync)],
    ) -> Result<Option<Row>, Error> {
        (*self).query_opt(query, params).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_quote_pg_ident_escapes_special_chars_and_rejects_invalid() {
        assert_eq!(quote_pg_ident("sp_1").unwrap(), "\"sp_1\"");
        assert_eq!(
            quote_pg_ident("step 1; DROP TABLE jobs; --").unwrap(),
            "\"step 1; DROP TABLE jobs; --\""
        );
        assert_eq!(
            quote_pg_ident("weird \"quote\"").unwrap(),
            "\"weird \"\"quote\"\"\""
        );
        assert_eq!(quote_pg_ident("保存点_测试").unwrap(), "\"保存点_测试\"");

        assert!(matches!(quote_pg_ident(""), Err(Error::InvalidQuery(_))));
        assert!(matches!(
            quote_pg_ident("bad\0name"),
            Err(Error::InvalidQuery(_))
        ));
    }

    #[test]
    fn test_ssl_mode_parse_supported_values() {
        assert_eq!(SslMode::parse("disable").unwrap(), SslMode::Disable);
        assert_eq!(SslMode::parse("DISABLE").unwrap(), SslMode::Disable);
        assert_eq!(SslMode::parse("prefer").unwrap(), SslMode::Prefer);
        assert_eq!(SslMode::parse("Prefer").unwrap(), SslMode::Prefer);
        assert_eq!(SslMode::parse("require").unwrap(), SslMode::Require);
        assert_eq!(SslMode::parse("REQUIRE").unwrap(), SslMode::Require);
        assert_eq!(SslMode::parse("verify-ca").unwrap(), SslMode::VerifyCa);
        assert_eq!(SslMode::parse("Verify-CA").unwrap(), SslMode::VerifyCa);
        assert_eq!(SslMode::parse("verify-full").unwrap(), SslMode::VerifyFull);
        assert_eq!(SslMode::parse("Verify-Full").unwrap(), SslMode::VerifyFull);
    }

    #[test]
    fn test_ssl_mode_parse_rejects_unsupported_values() {
        let invalid_err = SslMode::parse("invalid").unwrap_err();
        assert!(matches!(invalid_err, Error::UrlParse(_)));

        let allow_err = SslMode::parse("allow").unwrap_err();
        assert!(matches!(allow_err, Error::UrlParse(_)));
    }

    #[test]
    fn test_parse_url_query_params() {
        let parsed = parse_url_to_config(
            "postgres://alice:secret@db.example.com:5433/app_db\
             ?sslmode=verify-full&sslrootcert=/etc/ssl/ca.pem\
             &application_name=my_app&connect_timeout=15&unknown=ignored",
        )
        .unwrap();

        assert_eq!(parsed.config.host.as_deref(), Some("db.example.com"));
        assert_eq!(parsed.config.port, Some(5433));
        assert_eq!(parsed.config.user.as_deref(), Some("alice"));
        assert_eq!(parsed.config.password.as_deref(), Some("secret"));
        assert_eq!(parsed.config.dbname.as_deref(), Some("app_db"));
        assert_eq!(parsed.ssl_mode, Some(SslMode::VerifyFull));
        assert_eq!(
            parsed.ssl_root_cert.as_deref(),
            Some(Path::new("/etc/ssl/ca.pem"))
        );
        assert_eq!(
            parsed.config.ssl_mode,
            Some(deadpool_postgres::SslMode::Require)
        );
        assert_eq!(parsed.config.application_name.as_deref(), Some("my_app"));
        assert_eq!(parsed.config.connect_timeout, Some(Duration::from_secs(15)));
    }

    #[test]
    fn test_parse_url_connect_timeout_zero_disables_timeout() {
        let parsed =
            parse_url_to_config("postgres://alice:secret@localhost:5432/app_db?connect_timeout=0")
                .unwrap();
        assert_eq!(parsed.config.connect_timeout, None);

        let overridden = parse_url_to_config(
            "postgres://alice:secret@localhost:5432/app_db?connect_timeout=10&connect_timeout=0",
        )
        .unwrap();
        assert_eq!(overridden.config.connect_timeout, None);
    }

    #[test]
    fn test_parse_url_rejects_invalid_and_unsupported_ssl_params() {
        let err = parse_url_to_config(
            "postgres://alice:secret@localhost:5432/app_db?connect_timeout=abc",
        )
        .expect_err("expected UrlParse error for non-numeric connect_timeout");
        assert!(matches!(err, Error::UrlParse(_)));

        let empty_root = parse_url_to_config(
            "postgres://alice:secret@localhost:5432/app_db?sslmode=verify-ca&sslrootcert=",
        )
        .expect_err("expected UrlParse error for empty sslrootcert");
        assert!(matches!(empty_root, Error::UrlParse(_)));

        for param in ["sslcert=/tmp/c.pem", "sslkey=/tmp/k.pem", "sslpassword=pw"] {
            let url = format!("postgres://alice:secret@localhost:5432/app_db?{param}");
            let unsupported = parse_url_to_config(&url)
                .expect_err("expected UrlParse error for unsupported client-cert URL parameter");
            assert!(matches!(unsupported, Error::UrlParse(_)));
        }
    }

    #[test]
    fn test_from_url_disable_and_prefer_always_build_pool() {
        assert!(
            PooledConnection::from_url("postgres://u:p@localhost:5432/db?sslmode=disable").is_ok()
        );
        assert!(
            PooledConnection::from_url("postgres://u:p@localhost:5432/db?sslmode=prefer").is_ok()
        );
        assert!(PooledConnection::from_url("postgres://u:p@localhost:5432/db").is_ok());
    }

    #[test]
    fn test_from_url_sslrootcert_without_sslmode_returns_tls_error() {
        let err =
            PooledConnection::from_url("postgres://u:p@localhost:5432/db?sslrootcert=/tmp/ca.pem")
                .expect_err("sslrootcert without sslmode must fail");
        assert!(matches!(err, Error::Tls(_)));
    }

    #[test]
    fn test_pooled_connection_clone_and_debug_redacts_credentials() {
        let pool = PooledConnection::from_url(
            "postgres://alice:s3cr3t_p4ssw0rd@db.example.com:5432/mydb?sslmode=disable",
        )
        .unwrap();
        let cloned = pool.clone();

        let debug_str = format!("{:?}", cloned);
        assert!(debug_str.contains("PooledConnection"));
        assert!(debug_str.contains("max_size"));
        assert!(
            !debug_str.contains("s3cr3t_p4ssw0rd"),
            "Debug output must not leak password: {debug_str}"
        );
        assert!(
            !debug_str.contains("alice"),
            "Debug output must not leak username: {debug_str}"
        );
        assert!(
            !debug_str.contains("db.example.com"),
            "Debug output must not leak host/URL: {debug_str}"
        );
    }

    #[cfg(not(feature = "tls-rustls"))]
    #[test]
    fn test_from_url_tls_modes_fail_without_tls_feature() {
        for mode in ["require", "verify-ca", "verify-full"] {
            let url = format!("postgres://u:p@localhost:5432/db?sslmode={mode}");
            let err = PooledConnection::from_url(&url)
                .expect_err("expected TLS error when tls-rustls feature is disabled");
            assert!(matches!(err, Error::Tls(_)));
        }

        let mut cfg = Config::new();
        cfg.host = Some("localhost".to_string());
        cfg.dbname = Some("db".to_string());
        cfg.ssl_mode = Some(deadpool_postgres::SslMode::Require);
        let err_cfg = PooledConnection::from_config(cfg)
            .expect_err("expected TLS error for Config with SslMode::Require without tls-rustls");
        assert!(matches!(err_cfg, Error::Tls(_)));
    }

    #[cfg(feature = "tls-rustls")]
    #[test]
    fn test_from_url_tls_modes_and_sslrootcert_errors_with_tls_feature() {
        for mode in ["require", "verify-ca", "verify-full"] {
            let url = format!("postgres://u:p@localhost:5432/db?sslmode={mode}");
            assert!(
                PooledConnection::from_url(&url).is_ok(),
                "sslmode={mode} should construct pool with tls-rustls enabled"
            );
        }

        // Missing sslrootcert file fails at pool creation time for require/verify-ca/verify-full
        for mode in ["require", "verify-ca", "verify-full"] {
            let url = format!(
                "postgres://u:p@localhost:5432/db?sslmode={mode}&sslrootcert=/nonexistent/conservator-ca.pem"
            );
            let err = PooledConnection::from_url(&url)
                .expect_err("missing sslrootcert file must fail with Error::Tls");
            assert!(matches!(err, Error::Tls(_)));
        }

        let mut cfg = Config::new();
        cfg.host = Some("localhost".to_string());
        cfg.dbname = Some("db".to_string());
        cfg.ssl_mode = Some(deadpool_postgres::SslMode::Require);
        assert!(PooledConnection::from_config(cfg).is_ok());
    }
}
