//! 连接管理
//!
//! 提供基于 `deadpool-postgres` 的连接池管理

use crate::{Error, Executor, TransactionalExecutor};
use async_trait::async_trait;
use deadpool_postgres::{
    Config, ManagerConfig, Pool, PoolConfig, RecyclingMethod, Runtime, Timeouts,
};
use std::collections::{BTreeMap, HashMap};
use std::fmt;
#[cfg(any(feature = "tls-rustls", feature = "tls-rustls-ring"))]
use std::path::Path;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock, Weak};
use std::time::Duration;
use tokio_postgres::tls::{MakeTlsConnect, TlsConnect};
use tokio_postgres::{NoTls, Row, Socket, types::FromSql, types::ToSql};

/// SSL/TLS mode parsed from a PostgreSQL connection URL (`?sslmode=...`).
///
/// Semantics are aligned with PostgreSQL's `libpq`, except that omitting `sslmode` (without
/// `sslrootcert=system`) always uses plaintext (`NoTls`) so enabling the `tls-rustls` (or
/// `tls-rustls-ring`) Cargo feature is strictly additive and does not alter existing connections.
///
/// | `sslmode` | `libpq` behavior | `conservator` (`tls-rustls` / `tls-rustls-ring` enabled) | `conservator` (default features) |
/// |---|---|---|---|
/// | *(omitted)* | `prefer` (`verify-full` if `sslrootcert=system`) | Plaintext (`NoTls`, purely additive), or `verify-full` if `sslrootcert=system` | Plaintext (`NoTls`), or `Err(Error::Tls)` if `sslrootcert=system` |
/// | `disable` | Plaintext only | Plaintext (`NoTls`) | Plaintext (`NoTls`) |
/// | `prefer` | Try TLS (no cert check); fallback to plaintext if server declines | Try TLS (no cert check); fallback to plaintext on server `'N'` | Plaintext (`NoTls`) |
/// | `require` | Require TLS (no cert check; acts as `verify-ca` when `sslrootcert` is set) | Require TLS (no cert check; acts as `verify-ca` when PEM `sslrootcert` is set; rejects `sslrootcert=system`) | `Err(Error::Tls)` |
/// | `verify-ca` | Require TLS; verify certificate chain against CA (no hostname check) | Require TLS; verify cert chain against explicit PEM `sslrootcert` (no hostname check; missing `sslrootcert` returns `Err(Error::UrlParse)`) | `Err(Error::Tls)` (or `UrlParse` if `sslrootcert` omitted) |
/// | `verify-full` | Require TLS; verify certificate chain and hostname | Require TLS; verify cert chain and hostname against `sslrootcert` or bundled `webpki-roots` (`sslrootcert=system` also maps to `webpki-roots`) | `Err(Error::Tls)` |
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
    /// Matching `libpq`, if a PEM file `sslrootcert` is also provided in the URL, certificate
    /// chain verification (`verify-ca`) is enforced (`sslrootcert=system` is rejected and
    /// requires `sslmode=verify-full`).
    Require,
    /// Require TLS and verify the server certificate chain against an explicit PEM `sslrootcert`
    /// file, without verifying the server hostname (`sslmode=verify-ca`).
    ///
    /// Omitting `sslrootcert` or passing `sslrootcert=system` returns [`Error::UrlParse`] so
    /// public CAs are never trusted without hostname verification.
    VerifyCa,
    /// Require TLS with full certificate chain and hostname verification against `sslrootcert`
    /// (or bundled Mozilla `webpki-roots` when omitted or set to `sslrootcert=system`)
    /// (`sslmode=verify-full`).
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

    fn as_str(self) -> &'static str {
        match self {
            Self::Disable => "disable",
            Self::Prefer => "prefer",
            Self::Require => "require",
            Self::VerifyCa => "verify-ca",
            Self::VerifyFull => "verify-full",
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
    // Prefer `aws-lc-rs` whenever `tls-rustls` is enabled (including when both `tls-rustls`
    // and `tls-rustls-ring` are enabled simultaneously).
    std::sync::Arc::new(rustls::crypto::aws_lc_rs::default_provider())
}

#[cfg(all(feature = "tls-rustls-ring", not(feature = "tls-rustls")))]
fn default_rustls_provider() -> std::sync::Arc<rustls::crypto::CryptoProvider> {
    // Opt-in `ring` fallback for environments where building `aws-lc-rs` is undesirable
    // (for example, 32-bit Windows without NASM or constrained cross-compilation toolchains).
    #[allow(deprecated)]
    std::sync::Arc::new(rustls::crypto::ring::default_provider())
}

#[cfg(any(feature = "tls-rustls", feature = "tls-rustls-ring"))]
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
#[cfg(any(feature = "tls-rustls", feature = "tls-rustls-ring"))]
#[derive(Debug)]
struct NoCertificateVerification {
    provider: std::sync::Arc<rustls::crypto::CryptoProvider>,
}

#[cfg(any(feature = "tls-rustls", feature = "tls-rustls-ring"))]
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
#[cfg(any(feature = "tls-rustls", feature = "tls-rustls-ring"))]
#[derive(Debug)]
struct CaOnlyServerCertVerifier {
    inner: std::sync::Arc<rustls::client::WebPkiServerVerifier>,
}

#[cfg(any(feature = "tls-rustls", feature = "tls-rustls-ring"))]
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

#[cfg(any(feature = "tls-rustls", feature = "tls-rustls-ring"))]
fn build_rustls_no_verify_connector() -> Result<tokio_postgres_rustls::MakeRustlsConnect, Error> {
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

#[cfg(any(feature = "tls-rustls", feature = "tls-rustls-ring"))]
fn build_rustls_verify_ca_connector(
    ssl_root_cert: &Path,
) -> Result<tokio_postgres_rustls::MakeRustlsConnect, Error> {
    let root_store = load_root_cert_store(Some(ssl_root_cert))?;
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

#[cfg(any(feature = "tls-rustls", feature = "tls-rustls-ring"))]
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

#[derive(Debug, Clone, PartialEq, Eq)]
enum SslRootCert {
    /// `sslrootcert=system` — mapped to bundled Mozilla `webpki-roots`.
    ///
    /// Matching `libpq`, requires (and defaults omitted `sslmode` to) `sslmode=verify-full`;
    /// weaker modes (`disable`, `prefer`, `require`, `verify-ca`) are rejected with
    /// [`Error::UrlParse`].
    System,
    /// Explicit PEM file path.
    Path(PathBuf),
}

#[derive(Debug, Default)]
struct PgConfigExtras {
    /// Overrides `Config::target_session_attrs` when `read-only` is requested
    /// (`deadpool-postgres` 0.14 only exposes `Any` and `ReadWrite`).
    target_session_attrs: Option<tokio_postgres::config::TargetSessionAttrs>,
    #[cfg(not(target_arch = "wasm32"))]
    keepalives_interval: Option<Duration>,
    #[cfg(not(target_arch = "wasm32"))]
    keepalives_retries: Option<u32>,
    tcp_user_timeout: Option<Duration>,
}

#[derive(Debug)]
struct ParsedUrlConfig {
    config: Config,
    pg_extras: PgConfigExtras,
    ssl_mode: Option<SslMode>,
    ssl_root_cert: Option<SslRootCert>,
}

/// Returns `true` if `key` (already lowercase) is a valid PostgreSQL `libpq` URI query
/// parameter that `from_url` does not support (distinct from unknown/misspelled keys).
fn is_unsupported_libpq_key(key: &str) -> bool {
    matches!(
        key,
        "sslcert"
            | "sslkey"
            | "sslpassword"
            | "sslcrl"
            | "sslcrldir"
            | "sslcertmode"
            | "sslcompression"
            | "ssl_min_protocol_version"
            | "ssl_max_protocol_version"
            | "sslkeylogfile"
            | "host"
            | "passfile"
            | "service"
            | "requirepeer"
            | "krbsrvname"
            | "gsslib"
            | "gssdelegation"
            | "require_auth"
            | "scram_iterations"
            | "client_encoding"
            | "replication"
            | "oauth_issuer"
            | "oauth_client_id"
            | "oauth_client_secret"
            | "oauth_scope"
            | "ssl"
            | "min_protocol_version"
            | "max_protocol_version"
    )
}

/// Returns `true` if `key` (already lowercase) is any recognized PostgreSQL `libpq` /
/// `tokio-postgres` URI query parameter (supported or known-unsupported).
fn is_known_libpq_key(key: &str) -> bool {
    matches!(
        key,
        "sslmode"
            | "sslrootcert"
            | "sslnegotiation"
            | "channel_binding"
            | "application_name"
            | "fallback_application_name"
            | "connect_timeout"
            | "options"
            | "target_session_attrs"
            | "load_balance_hosts"
            | "keepalives"
            | "keepalives_idle"
            | "keepalives_interval"
            | "keepalives_count"
            | "keepalives_retries"
            | "tcp_user_timeout"
            | "user"
            | "password"
            | "dbname"
            | "port"
            | "hostaddr"
            | "gssencmode"
            | "sslsni"
    ) || is_unsupported_libpq_key(key)
}

fn decode_hex_nibble(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

/// Percent-decode an RFC 3986 URL component (`username`, `password`, or `dbname`).
///
/// Unlike form-urlencoded query values, `+` is preserved literally. Rejects malformed `%`
/// escapes, decoded NUL bytes, and invalid UTF-8 without echoing the raw component value so
/// credentials are never leaked into error messages.
fn percent_decode_url_component(raw: &str, component: &str) -> Result<String, Error> {
    let bytes = raw.as_bytes();
    let mut decoded = Vec::with_capacity(bytes.len());
    let mut i = 0usize;

    while i < bytes.len() {
        let byte = if bytes[i] == b'%' {
            if i + 2 >= bytes.len() {
                return Err(Error::UrlParse(format!(
                    "invalid percent-encoding in URL {component}"
                )));
            }
            let hi = decode_hex_nibble(bytes[i + 1]).ok_or_else(|| {
                Error::UrlParse(format!("invalid percent-encoding in URL {component}"))
            })?;
            let lo = decode_hex_nibble(bytes[i + 2]).ok_or_else(|| {
                Error::UrlParse(format!("invalid percent-encoding in URL {component}"))
            })?;
            i += 3;
            (hi << 4) | lo
        } else {
            let b = bytes[i];
            i += 1;
            b
        };

        if byte == 0 {
            return Err(Error::UrlParse(format!(
                "URL {component} must not contain NUL bytes"
            )));
        }
        decoded.push(byte);
    }

    String::from_utf8(decoded).map_err(|_| {
        Error::UrlParse(format!(
            "URL {component} is not valid UTF-8 after percent-decoding"
        ))
    })
}

fn parse_url_to_config(url: &str) -> Result<ParsedUrlConfig, Error> {
    let parsed_url = url::Url::parse(url).map_err(|e| Error::UrlParse(e.to_string()))?;

    let mut config = Config::new();
    let mut pg_extras = PgConfigExtras::default();

    if let Some(host) = parsed_url.host() {
        // Strip IPv6 brackets (`[::1]` -> `::1`) via `url::Host::Ipv6` so `tokio-postgres`
        // connects directly to IPv6 literals instead of trying to resolve `[::1]` as a hostname.
        // Domain hosts are percent-decoded like libpq, so `postgresql://%2Fvar%2Frun%2Fpostgresql/db`
        // names the Unix socket directory `/var/run/postgresql`.
        let host_string = match host {
            url::Host::Domain(d) => percent_decode_url_component(d, "host")?,
            url::Host::Ipv4(addr) => addr.to_string(),
            url::Host::Ipv6(addr) => addr.to_string(),
        };
        if !host_string.is_empty() {
            config.host = Some(host_string);
        }
    }
    if let Some(port) = parsed_url.port() {
        config.port = Some(port);
    }

    if !parsed_url.username().is_empty() {
        config.user = Some(percent_decode_url_component(
            parsed_url.username(),
            "username",
        )?);
    }
    if let Some(password) = parsed_url.password() {
        config.password = Some(percent_decode_url_component(password, "password")?);
    }

    let path = parsed_url.path().trim_start_matches('/');
    if !path.is_empty() {
        config.dbname = Some(percent_decode_url_component(path, "dbname")?);
    }

    let mut parsed_ssl_mode: Option<SslMode> = None;
    let mut ssl_root_cert: Option<SslRootCert> = None;
    let mut ssl_negotiation_direct = false;
    let mut application_name: Option<String> = None;
    let mut fallback_application_name: Option<String> = None;

    // Decode query parameters strictly per RFC 3986 percent-encoding (preserving `+` literally,
    // matching libpq rather than `application/x-www-form-urlencoded`).
    if let Some(raw_query) = parsed_url.query() {
        for pair in raw_query.split('&') {
            if pair.is_empty() {
                continue;
            }
            let Some((raw_key, raw_value)) = pair.split_once('=') else {
                let key = percent_decode_url_component(pair, "query parameter name")?;
                return Err(Error::UrlParse(format!(
                    "query parameter '{key}' is missing '=' (expected key=value)"
                )));
            };
            let key = percent_decode_url_component(raw_key, "query parameter name")?;
            let value =
                percent_decode_url_component(raw_value, &format!("query parameter '{key}'"))?;

            match key.as_str() {
                "sslmode" => {
                    let mode = SslMode::parse(&value)?;
                    parsed_ssl_mode = Some(mode);
                    config.ssl_mode = Some(mode.into());
                }
                "sslrootcert" => {
                    if value.is_empty() {
                        return Err(Error::UrlParse("sslrootcert must not be empty".to_string()));
                    }
                    if value.eq_ignore_ascii_case("system") {
                        // Mapped to bundled Mozilla `webpki-roots` (unlike libpq, which reads the OS
                        // trust store). Matching libpq, requires (and defaults omitted sslmode to)
                        // `sslmode=verify-full`.
                        ssl_root_cert = Some(SslRootCert::System);
                    } else {
                        ssl_root_cert = Some(SslRootCert::Path(PathBuf::from(&value)));
                    }
                }
                "sslnegotiation" => match value.to_ascii_lowercase().as_str() {
                    "postgres" => {
                        ssl_negotiation_direct = false;
                    }
                    "direct" => {
                        // `direct` (PostgreSQL 17 ALPN direct TLS) is not exposed by
                        // deadpool-postgres/tokio-postgres, so we fall back to standard SSLRequest
                        // negotiation without weakening TLS certificate verification.
                        ssl_negotiation_direct = true;
                    }
                    other => {
                        return Err(Error::UrlParse(format!(
                            "invalid sslnegotiation '{}': expected one of postgres, direct",
                            other
                        )));
                    }
                },
                "channel_binding" => {
                    let binding = match value.to_ascii_lowercase().as_str() {
                        "disable" => deadpool_postgres::ChannelBinding::Disable,
                        "prefer" => deadpool_postgres::ChannelBinding::Prefer,
                        "require" => deadpool_postgres::ChannelBinding::Require,
                        other => {
                            return Err(Error::UrlParse(format!(
                                "invalid channel_binding '{}': expected one of disable, prefer, require",
                                other
                            )));
                        }
                    };
                    config.channel_binding = Some(binding);
                }
                "application_name" => {
                    application_name = Some(value).filter(|v| !v.is_empty());
                }
                "fallback_application_name" => {
                    fallback_application_name = Some(value).filter(|v| !v.is_empty());
                }
                "options" => {
                    if value.is_empty() {
                        config.options = None;
                    } else {
                        config.options = Some(value);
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
                "tcp_user_timeout" => {
                    let ms = value.parse::<u64>().map_err(|_| {
                        Error::UrlParse(format!(
                            "invalid tcp_user_timeout '{}': expected non-negative integer milliseconds",
                            value
                        ))
                    })?;
                    if ms > 0 {
                        pg_extras.tcp_user_timeout = Some(Duration::from_millis(ms));
                    } else {
                        pg_extras.tcp_user_timeout = None;
                    }
                }
                "keepalives" => {
                    let keepalives = value.parse::<u64>().map_err(|_| {
                        Error::UrlParse(format!(
                            "invalid keepalives '{}': expected 0 or non-zero integer",
                            value
                        ))
                    })?;
                    config.keepalives = Some(keepalives != 0);
                }
                "keepalives_idle" => {
                    let secs = value.parse::<u64>().map_err(|_| {
                        Error::UrlParse(format!(
                            "invalid keepalives_idle '{}': expected non-negative integer seconds",
                            value
                        ))
                    })?;
                    #[cfg(not(target_arch = "wasm32"))]
                    {
                        if secs > 0 {
                            config.keepalives_idle = Some(Duration::from_secs(secs));
                        } else {
                            config.keepalives_idle = None;
                        }
                    }
                    #[cfg(target_arch = "wasm32")]
                    {
                        let _ = secs;
                    }
                }
                "keepalives_interval" => {
                    let secs = value.parse::<u64>().map_err(|_| {
                        Error::UrlParse(format!(
                            "invalid keepalives_interval '{}': expected non-negative integer seconds",
                            value
                        ))
                    })?;
                    #[cfg(not(target_arch = "wasm32"))]
                    {
                        if secs > 0 {
                            pg_extras.keepalives_interval = Some(Duration::from_secs(secs));
                        } else {
                            pg_extras.keepalives_interval = None;
                        }
                    }
                    #[cfg(target_arch = "wasm32")]
                    {
                        let _ = secs;
                    }
                }
                "keepalives_count" | "keepalives_retries" => {
                    let retries = value.parse::<u32>().map_err(|_| {
                        Error::UrlParse(format!(
                            "invalid {} '{}': expected non-negative integer",
                            key, value
                        ))
                    })?;
                    #[cfg(not(target_arch = "wasm32"))]
                    {
                        if retries > 0 {
                            pg_extras.keepalives_retries = Some(retries);
                        } else {
                            pg_extras.keepalives_retries = None;
                        }
                    }
                    #[cfg(target_arch = "wasm32")]
                    {
                        let _ = retries;
                    }
                }
                "target_session_attrs" => match value.as_str() {
                    "any" => {
                        config.target_session_attrs =
                            Some(deadpool_postgres::TargetSessionAttrs::Any);
                        pg_extras.target_session_attrs =
                            Some(tokio_postgres::config::TargetSessionAttrs::Any);
                    }
                    "read-write" => {
                        config.target_session_attrs =
                            Some(deadpool_postgres::TargetSessionAttrs::ReadWrite);
                        pg_extras.target_session_attrs =
                            Some(tokio_postgres::config::TargetSessionAttrs::ReadWrite);
                    }
                    "read-only" => {
                        config.target_session_attrs = None;
                        pg_extras.target_session_attrs =
                            Some(tokio_postgres::config::TargetSessionAttrs::ReadOnly);
                    }
                    "primary" | "standby" | "prefer-standby" => {
                        return Err(Error::UrlParse(format!(
                            "target_session_attrs='{}' is a valid libpq value but is not \
                             supported by tokio-postgres (supported: any, read-write, read-only)",
                            value
                        )));
                    }
                    other => {
                        return Err(Error::UrlParse(format!(
                            "invalid target_session_attrs '{}': expected one of any, read-write, read-only",
                            other
                        )));
                    }
                },
                "load_balance_hosts" => match value.as_str() {
                    "disable" => {
                        config.load_balance_hosts =
                            Some(deadpool_postgres::LoadBalanceHosts::Disable);
                    }
                    "random" => {
                        config.load_balance_hosts =
                            Some(deadpool_postgres::LoadBalanceHosts::Random);
                    }
                    other => {
                        return Err(Error::UrlParse(format!(
                            "invalid load_balance_hosts '{}': expected one of disable, random",
                            other
                        )));
                    }
                },
                "user" => {
                    if value.is_empty() {
                        config.user = None;
                    } else {
                        config.user = Some(value);
                    }
                }
                "password" => {
                    if value.is_empty() {
                        config.password = None;
                    } else {
                        config.password = Some(value);
                    }
                }
                "dbname" => {
                    if value.is_empty() {
                        config.dbname = None;
                    } else {
                        config.dbname = Some(value);
                    }
                }
                "port" => {
                    if value.contains(',') {
                        return Err(Error::UrlParse(
                            "comma-separated multi-host 'port' query parameter is not supported \
                             by from_url; use `from_config` or `from_config_with_tls` instead"
                                .to_string(),
                        ));
                    }
                    if value.is_empty() {
                        config.port = None;
                    } else {
                        let port = value.parse::<u16>().map_err(|_| {
                            Error::UrlParse(format!(
                                "invalid port '{}': expected integer between 1 and 65535",
                                value
                            ))
                        })?;
                        if port == 0 {
                            return Err(Error::UrlParse(
                                "invalid port '0': expected integer between 1 and 65535"
                                    .to_string(),
                            ));
                        }
                        config.port = Some(port);
                    }
                }
                "hostaddr" => {
                    if value.contains(',') {
                        return Err(Error::UrlParse(
                            "comma-separated multi-host 'hostaddr' query parameter is not \
                             supported by from_url; use `from_config` or `from_config_with_tls` \
                             instead"
                                .to_string(),
                        ));
                    }
                    if value.is_empty() {
                        config.hostaddr = None;
                    } else {
                        let addr = value.parse::<std::net::IpAddr>().map_err(|_| {
                            Error::UrlParse(format!(
                                "invalid hostaddr '{}': expected numeric IPv4 or IPv6 address",
                                value
                            ))
                        })?;
                        config.hostaddr = Some(addr);
                    }
                }
                "gssencmode" => match value.to_ascii_lowercase().as_str() {
                    "disable" => {
                        // tokio-postgres does not support GSSAPI encryption, so `disable` matches
                        // actual behavior.
                    }
                    "prefer" | "require" => {
                        return Err(Error::UrlParse(format!(
                            "gssencmode='{}' is not supported by from_url \
                             (tokio-postgres does not support GSSAPI encryption; \
                             use gssencmode=disable or omit it)",
                            value
                        )));
                    }
                    other => {
                        return Err(Error::UrlParse(format!(
                            "invalid gssencmode '{}': expected disable \
                             (prefer and require are not supported)",
                            other
                        )));
                    }
                },
                "sslsni" => match value.as_str() {
                    "1" => {
                        // rustls always sends SNI for DNS hostnames, matching sslsni=1.
                    }
                    "0" => {
                        return Err(Error::UrlParse(
                            "sslsni=0 is not supported by from_url \
                             (rustls always enables TLS SNI; omit sslsni or use sslsni=1)"
                                .to_string(),
                        ));
                    }
                    other => {
                        return Err(Error::UrlParse(format!(
                            "invalid sslsni '{}': expected 1 (sslsni=0 is not supported)",
                            other
                        )));
                    }
                },
                "sslcert" | "sslkey" | "sslpassword" | "sslcrl" | "sslcrldir" => {
                    return Err(Error::UrlParse(format!(
                        "libpq parameter '{}' is not supported by from_url or from_url_with_tls; \
                         remove it from the URL and configure TLS via `from_config_with_tls` instead",
                        key
                    )));
                }
                "host" => {
                    return Err(Error::UrlParse(
                        "libpq parameter 'host' (multi-host / host override) is not supported by \
                         from_url or from_url_with_tls; put the host in the URL authority (a Unix \
                         socket directory can be percent-encoded, e.g. \
                         postgresql://%2Fvar%2Frun%2Fpostgresql/db) or use `from_config` / \
                         `from_config_with_tls` instead"
                            .to_string(),
                    ));
                }
                "ssl" => {
                    return Err(Error::UrlParse(
                        "libpq parameter 'ssl' is valid in libpq but not supported by from_url; \
                         use sslmode=require instead"
                            .to_string(),
                    ));
                }
                other if is_unsupported_libpq_key(other) => {
                    return Err(Error::UrlParse(format!(
                        "libpq parameter '{other}' is valid in libpq but not supported by \
                         from_url; use `from_config` or `from_config_with_tls` if applicable"
                    )));
                }
                other => {
                    let lower = other.to_ascii_lowercase();
                    if is_known_libpq_key(&lower) {
                        return Err(Error::UrlParse(format!(
                            "invalid query parameter '{other}': PostgreSQL URI parameter names are \
                             case-sensitive (use lowercase '{lower}')"
                        )));
                    }
                    return Err(Error::UrlParse(format!(
                        "unrecognized query parameter '{other}' in PostgreSQL connection URL"
                    )));
                }
            }
        }
    }

    // Like libpq, `fallback_application_name` applies only when `application_name` is unset or
    // empty, whatever order the two parameters appear in.
    config.application_name = application_name.or(fallback_application_name);

    // Matching libpq 16+, `sslrootcert=system` defaults omitted `sslmode` to `verify-full`,
    // so deadpool/tokio-postgres must require TLS rather than falling back to plaintext.
    if parsed_ssl_mode.is_none() && ssl_root_cert == Some(SslRootCert::System) {
        config.ssl_mode = Some(deadpool_postgres::SslMode::Require);
    }
    let effective_ssl_mode = match (parsed_ssl_mode, &ssl_root_cert) {
        (None, Some(SslRootCert::System)) => Some(SslMode::VerifyFull),
        (mode, _) => mode,
    };

    // Like libpq, a URL with only `hostaddr` (no host in the authority) connects to that address
    // and has no host name to verify: libpq sends no SNI and rejects `verify-full`, and so do we.
    // For other modes the address also becomes the host (an IP server name, so rustls sends no
    // SNI and `verify-ca` checks only the chain); without a host, deadpool would add its default
    // Unix socket hosts and tokio-postgres would reject the host/hostaddr count mismatch.
    if let Some(addr) = config.hostaddr.filter(|_| config.host.is_none()) {
        if effective_ssl_mode == Some(SslMode::VerifyFull) {
            return Err(Error::UrlParse(
                "host name must be specified for verify-full: hostaddr alone gives no name to \
                 check the server certificate against; put the server's host name in the URL \
                 authority (e.g. postgres://db.example.com/db?hostaddr=...)"
                    .to_string(),
            ));
        }
        config.host = Some(addr.to_string());
    }

    // Matching libpq 17+, `sslnegotiation=direct` is only valid with required-TLS modes
    // (`require`, `verify-ca`, `verify-full`, or omitted `sslmode` upgraded by `sslrootcert=system`).
    if ssl_negotiation_direct {
        match effective_ssl_mode {
            Some(SslMode::Require | SslMode::VerifyCa | SslMode::VerifyFull) => {}
            Some(weak) => {
                return Err(Error::UrlParse(format!(
                    "sslnegotiation=direct may not be used with sslmode={} \
                     (requires require, verify-ca, or verify-full)",
                    weak.as_str()
                )));
            }
            None => {
                return Err(Error::UrlParse(
                    "sslnegotiation=direct requires sslmode=require, verify-ca, or verify-full"
                        .to_string(),
                ));
            }
        }
    }

    Ok(ParsedUrlConfig {
        config,
        pg_extras,
        ssl_mode: parsed_ssl_mode,
        ssl_root_cert,
    })
}

/// Validate `sslmode` + `sslrootcert` combinations consistently across feature configurations.
fn validate_ssl_mode_and_root_cert(
    ssl_mode: Option<SslMode>,
    ssl_root_cert: Option<&SslRootCert>,
) -> Result<(Option<SslMode>, Option<&PathBuf>), Error> {
    match (ssl_mode, ssl_root_cert) {
        (None | Some(SslMode::VerifyFull), Some(SslRootCert::System)) => {
            Ok((Some(SslMode::VerifyFull), None))
        }
        (Some(weak), Some(SslRootCert::System)) => Err(Error::UrlParse(format!(
            "weak sslmode \"{}\" may not be used with sslrootcert=system (use verify-full)",
            weak.as_str()
        ))),
        (Some(SslMode::VerifyCa), None) => Err(Error::UrlParse(
            "sslmode=verify-ca requires an explicit sslrootcert PEM file path \
             (or use sslmode=verify-full to verify against bundled webpki-roots)"
                .to_string(),
        )),
        (mode, Some(SslRootCert::Path(path))) => Ok((mode, Some(path))),
        (mode, None) => Ok((mode, None)),
    }
}

/// Build a `tokio_postgres::Config` from `deadpool_postgres::Config`, explicitly forwarding
/// fields that `deadpool-postgres` 0.14.x exposes on `Config` but omits in `get_pg_config()`,
/// plus any URL-parsed `tokio-postgres`-only options (`PgConfigExtras`).
fn build_pg_config_with_extras(
    config: &Config,
    extras: &PgConfigExtras,
) -> Result<tokio_postgres::Config, deadpool_postgres::CreatePoolError> {
    let mut pg_config = config
        .get_pg_config()
        .map_err(deadpool_postgres::CreatePoolError::Config)?;
    if let Some(channel_binding) = config.channel_binding {
        pg_config.channel_binding(channel_binding.into());
    }
    if let Some(target_session_attrs) = extras.target_session_attrs {
        pg_config.target_session_attrs(target_session_attrs);
    } else if let Some(target_session_attrs) = config.target_session_attrs {
        pg_config.target_session_attrs(target_session_attrs.into());
    }
    if let Some(load_balance_hosts) = config.load_balance_hosts {
        pg_config.load_balance_hosts(load_balance_hosts.into());
    }
    #[cfg(not(target_arch = "wasm32"))]
    if let Some(keepalives_interval) = extras.keepalives_interval {
        pg_config.keepalives_interval(keepalives_interval);
    }
    #[cfg(not(target_arch = "wasm32"))]
    if let Some(keepalives_retries) = extras.keepalives_retries {
        pg_config.keepalives_retries(keepalives_retries);
    }
    if let Some(tcp_user_timeout) = extras.tcp_user_timeout {
        pg_config.tcp_user_timeout(tcp_user_timeout);
    }
    Ok(pg_config)
}

/// Default per-connection maximum number of cached prepared statements.
///
/// When a connection's prepared statement cache exceeds this capacity, the least-recently-used
/// statement is evicted from the cache and closed on the PostgreSQL server.
pub const DEFAULT_STATEMENT_CACHE_CAPACITY: usize = 256;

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

/// Locale-independent predicate matching PostgreSQL's
/// `"cached plan must not change result type"` error (SQLSTATE `0A000`, emitted by
/// `RevalidateCachedQuery` in PostgreSQL's `plancache.c`).
///
/// Checking `DbError::routine()` works even when the server configures localized
/// `lc_messages`; English message matching is only used as a fallback if a proxy
/// strips the `R` (routine) field from the wire error.
fn matches_cached_plan_changed(
    code: &tokio_postgres::error::SqlState,
    routine: Option<&str>,
    message: &str,
) -> bool {
    if *code != tokio_postgres::error::SqlState::FEATURE_NOT_SUPPORTED {
        return false;
    }
    match routine {
        Some("RevalidateCachedQuery") => true,
        None => message.contains("cached plan must not change result type"),
        Some(_) => false,
    }
}

/// Returns `true` when PostgreSQL rejects execution of a cached prepared statement because
/// underlying DDL changed its result row type (SQLSTATE `0A000`, `RevalidateCachedQuery`).
fn is_cached_plan_changed_error(err: &tokio_postgres::Error) -> bool {
    let Some(db_err) = err.as_db_error() else {
        return false;
    };
    matches_cached_plan_changed(db_err.code(), db_err.routine(), db_err.message())
}

#[derive(Debug, Default)]
struct LruKeySet {
    tick: u64,
    key_to_tick: HashMap<Arc<str>, u64>,
    tick_to_key: BTreeMap<u64, Arc<str>>,
}

impl LruKeySet {
    /// Mark `query` as most-recently-used.
    ///
    /// On a cache hit, moves the existing `Arc<str>` key to the new tick with zero heap
    /// allocation; allocates once only when inserting a new SQL string.
    fn touch(&mut self, query: &str) {
        self.tick = self.tick.wrapping_add(1);
        let tick = self.tick;
        if let Some(old_tick) = self.key_to_tick.get_mut(query) {
            let prev_tick = *old_tick;
            *old_tick = tick;
            if let Some(existing_key) = self.tick_to_key.remove(&prev_tick) {
                self.tick_to_key.insert(tick, existing_key);
            }
        } else {
            let key: Arc<str> = Arc::from(query);
            self.key_to_tick.insert(Arc::clone(&key), tick);
            self.tick_to_key.insert(tick, key);
        }
    }

    fn evict_to_capacity(&mut self, max_capacity: usize) -> Vec<Arc<str>> {
        let mut evicted = Vec::new();
        while self.key_to_tick.len() > max_capacity {
            if let Some((_, oldest_key)) = self.tick_to_key.pop_first() {
                self.key_to_tick.remove(&oldest_key);
                evicted.push(oldest_key);
            } else {
                break;
            }
        }
        evicted
    }

    fn remove(&mut self, query: &str) {
        if let Some(old_tick) = self.key_to_tick.remove(query) {
            self.tick_to_key.remove(&old_tick);
        }
    }

    fn clear(&mut self) {
        self.key_to_tick.clear();
        self.tick_to_key.clear();
    }

    fn is_empty(&self) -> bool {
        self.key_to_tick.is_empty()
    }

    #[cfg(test)]
    fn len(&self) -> usize {
        self.key_to_tick.len()
    }
}

/// Per-connection LRU state with its own `Mutex` so concurrent queries on different
/// pooled connections never contend on a pool-wide lock.
struct ConnectionLru<T = deadpool_postgres::StatementCache> {
    #[cfg_attr(not(test), allow(dead_code))]
    id: u64,
    cache: Weak<T>,
    keys: Mutex<LruKeySet>,
}

impl<T> ConnectionLru<T> {
    fn clear_keys(&self) {
        let mut keys = self
            .keys
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        keys.clear();
    }
}

impl ConnectionLru<deadpool_postgres::StatementCache> {
    fn sync_if_cache_empty(&self, cache: &Arc<deadpool_postgres::StatementCache>) {
        if cache.size() == 0 {
            let mut keys = self
                .keys
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if !keys.is_empty() {
                keys.clear();
            }
        }
    }

    fn record_and_evict(
        &self,
        cache: &Arc<deadpool_postgres::StatementCache>,
        query: &str,
        max_capacity: usize,
    ) {
        let evicted = {
            let mut keys = self
                .keys
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            keys.touch(query);
            keys.evict_to_capacity(max_capacity)
        };

        // Drop removed `Statement` handles outside the per-connection lock so `tokio-postgres`
        // immediately queues protocol-level `Close + Sync` messages to free server-side statements.
        for old_query in evicted {
            drop(cache.remove(&old_query, &[]));
        }
    }

    fn remove(&self, cache: &Arc<deadpool_postgres::StatementCache>, query: &str) {
        {
            let mut keys = self
                .keys
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            keys.remove(query);
        }
        drop(cache.remove(query, &[]));
    }
}

/// Pool-level registry assigning each physical connection a unique monotonic ID and its
/// own [`ConnectionLru`] instance.
///
/// Keying by monotonic ID (never by pointer address) and verifying live identity via
/// `Weak::upgrade()` + `Arc::ptr_eq` guarantees freed-address reuse cannot alias a new
/// connection onto a dead connection's LRU state. Queries execute solely against the
/// checked-out connection's per-connection `Mutex` without touching this registry.
struct StatementCacheLruRegistry<T = deadpool_postgres::StatementCache> {
    next_id: AtomicU64,
    connections: RwLock<HashMap<u64, Arc<ConnectionLru<T>>>>,
}

impl<T> Default for StatementCacheLruRegistry<T> {
    fn default() -> Self {
        Self {
            next_id: AtomicU64::new(1),
            connections: RwLock::new(HashMap::new()),
        }
    }
}

impl<T> StatementCacheLruRegistry<T> {
    fn new() -> Self {
        Self::default()
    }

    fn get_or_register(&self, cache: &Arc<T>) -> Arc<ConnectionLru<T>> {
        {
            let connections = self
                .connections
                .read()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            for entry in connections.values() {
                if entry
                    .cache
                    .upgrade()
                    .is_some_and(|live| Arc::ptr_eq(&live, cache))
                {
                    return Arc::clone(entry);
                }
            }
        }

        let mut connections = self
            .connections
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        connections.retain(|_, entry| entry.cache.strong_count() > 0);
        for entry in connections.values() {
            if entry
                .cache
                .upgrade()
                .is_some_and(|live| Arc::ptr_eq(&live, cache))
            {
                return Arc::clone(entry);
            }
        }

        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let entry = Arc::new(ConnectionLru {
            id,
            cache: Arc::downgrade(cache),
            keys: Mutex::new(LruKeySet::default()),
        });
        connections.insert(id, Arc::clone(&entry));
        entry
    }

    fn clear(&self) {
        let mut connections = self
            .connections
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        connections.retain(|_, entry| entry.cache.strong_count() > 0);
        for entry in connections.values() {
            entry.clear_keys();
        }
    }
}

/// 连接池包装器
///
/// 提供便捷的方法来创建和管理 PostgreSQL 连接池。
/// `PooledConnection` 内部基于引用计数（`Arc`），可以低成本 `Clone` 并放入共享应用状态。
/// 其 `Debug` 实现仅输出连接池状态统计，不会打印连接串或密码。
#[derive(Clone)]
pub struct PooledConnection {
    pool: Pool,
    /// `ManagerConfig` the pool was built with; `None` when wrapping an existing pool
    /// (`From<Pool>`), whose manager config `deadpool-postgres` does not expose.
    manager_config: Option<Arc<ManagerConfig>>,
    statement_cache_enabled: bool,
    statement_cache_capacity: usize,
    statement_cache_lru: Arc<StatementCacheLruRegistry>,
}

impl fmt::Debug for PooledConnection {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let status = self.pool.status();
        f.debug_struct("PooledConnection")
            .field("size", &status.size)
            .field("available", &status.available)
            .field("waiting", &status.waiting)
            .field("max_size", &status.max_size)
            .field("statement_cache_enabled", &self.statement_cache_enabled)
            .field("statement_cache_capacity", &self.statement_cache_capacity)
            .finish()
    }
}

impl PooledConnection {
    /// Create a connection pool from a PostgreSQL connection URL.
    ///
    /// Supports query parameters:
    /// - `sslmode`: `disable`, `prefer`, `require`, `verify-ca`, or `verify-full`
    /// - `sslrootcert`: path to a PEM CA certificate bundle, or `system`:
    ///   - `sslrootcert=system` maps to the bundled Mozilla `webpki-roots` CA set (rather than
    ///     reading the OS trust store as `libpq` does) and, matching `libpq`, requires (and
    ///     defaults an omitted `sslmode` to) `sslmode=verify-full`; weaker modes (`disable`,
    ///     `prefer`, `require`, `verify-ca`) return [`Error::UrlParse`].
    ///   - `sslmode=verify-ca` requires an explicit PEM file path via `sslrootcert` (omitting it
    ///     returns [`Error::UrlParse`] so public CAs are never trusted without hostname checks).
    /// - `sslnegotiation`: `postgres` or `direct` (`direct` is accepted for compatibility with
    ///   hosted PostgreSQL URIs when paired with `require`, `verify-ca`, or `verify-full` and
    ///   falls back to standard PostgreSQL `SSLRequest` negotiation without weakening TLS
    ///   verification; pairing `direct` with `disable`, `prefer`, or omitted `sslmode` returns
    ///   [`Error::UrlParse`], matching `libpq`)
    /// - `channel_binding`: `disable`, `prefer`, or `require` (mapped to
    ///   `deadpool_postgres::Config::channel_binding`)
    /// - `application_name` / `fallback_application_name`: PostgreSQL session application name
    ///   (the fallback applies whenever `application_name` is absent or empty, in any order)
    /// - `options`: command-line options forwarded to PostgreSQL startup (`Config::options`)
    /// - `connect_timeout`: connection timeout in seconds (`0` disables timeout, matching `libpq`)
    /// - `tcp_user_timeout`: TCP user timeout in milliseconds (`0` leaves default)
    /// - `keepalives` (`0`/`1`), `keepalives_idle` (seconds), `keepalives_interval` (seconds),
    ///   `keepalives_count` / `keepalives_retries` (probe count)
    /// - `target_session_attrs`: `any`, `read-write`, or `read-only`
    /// - `load_balance_hosts`: `disable` or `random`
    /// - `hostaddr`: numeric IPv4/IPv6 server address. When the URL authority has no host, the
    ///   connection goes to that address without SNI, and `sslmode=verify-full` is rejected because
    ///   there is no host name to verify (both as in `libpq`)
    /// - `user`, `password`, `dbname`, `port`: query overrides (take precedence over URI authority/path, matching `libpq`)
    /// - `gssencmode=disable` and `sslsni=1` (accepted as matching `tokio-postgres` / `rustls` behavior; other values return [`Error::UrlParse`])
    ///
    /// IPv6 literal hosts (`[::1]`) have their brackets stripped before passing to `tokio-postgres`.
    /// Percent-encoded `host`, `username`, `password`, `dbname`, and query parameter names/values
    /// are decoded per RFC 3986 (`+` is preserved literally; encode literal `%` as `%25`; malformed
    /// escapes, NUL bytes, or non-UTF-8 sequences return [`Error::UrlParse`] without leaking values),
    /// so a Unix socket directory can be written as `postgresql://%2Fvar%2Frun%2Fpostgresql/db`.
    /// PostgreSQL never offers TLS on Unix sockets, so a socket host needs `sslmode=disable` or
    /// `prefer` (or no `sslmode`); `require` and `verify-*` fail to connect. This is stricter than
    /// `libpq`, which ignores `sslmode` for Unix-domain sockets.
    /// Every query parameter must be `key=value`; a bare key returns [`Error::UrlParse`].
    ///
    /// Matching `libpq`, query parameter names are strictly lowercase and fail closed:
    /// non-lowercase variants (such as `SSLMODE` or `sslMode`), valid-in-`libpq` but unsupported
    /// parameters (such as `sslcert`, `sslkey`, `sslpassword`, `sslcrl`, `sslcrldir`, `host`,
    /// `passfile`, `service`, `ssl`, `min_protocol_version`), and unrecognized query parameters all
    /// return distinct [`Error::UrlParse`] errors instead of being silently ignored (configure
    /// advanced options via [`Self::from_config`] or [`Self::from_config_with_tls`]).
    ///
    /// The pool uses the `deadpool-postgres` defaults: `max_size` of twice the number of logical
    /// CPUs, no wait/create/recycle timeouts, FIFO queueing, and [`RecyclingMethod::Fast`]. Use
    /// [`Self::from_url_with_pool_config`] to set them from the same URL, and
    /// [`Self::max_size`], [`Self::timeouts`], and [`Self::recycling_method`] to read them back.
    ///
    /// # TLS behavior (compared with `libpq`)
    ///
    /// | `sslmode` | `libpq` | `conservator` (`tls-rustls` / `tls-rustls-ring`) | `conservator` (default) |
    /// |---|---|---|---|
    /// | *(omitted)* | `prefer` (`verify-full` if `sslrootcert=system`) | Plaintext (`NoTls`), or `verify-full` if `sslrootcert=system` | Plaintext (`NoTls`), or `Err(Error::Tls)` if `sslrootcert=system` |
    /// | `disable` | Plaintext | Plaintext (`NoTls`); rejects `sslrootcert=system` | Plaintext (`NoTls`); rejects `sslrootcert=system` |
    /// | `prefer` | TLS (no verify), fallback to plaintext | TLS (no verify), fallback on `'N'`; rejects `sslrootcert=system` | Plaintext (`NoTls`); rejects `sslrootcert=system` |
    /// | `require` | TLS (no verify); `verify-ca` if PEM `sslrootcert` set | TLS (no verify); `verify-ca` if PEM `sslrootcert` set; rejects `sslrootcert=system` | `Err(Error::Tls)` (`UrlParse` for `sslrootcert=system`) |
    /// | `verify-ca` | TLS + CA chain check (`sslrootcert` required) | TLS + CA chain check (explicit PEM `sslrootcert` required) | `Err(Error::Tls)` (`UrlParse` if `sslrootcert` missing/`system`) |
    /// | `verify-full` | TLS + CA chain + hostname check | TLS + CA chain + hostname check (PEM `sslrootcert` or bundled `webpki-roots` when omitted/`system`) | `Err(Error::Tls)` |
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
            &parsed.pg_extras,
            parsed.ssl_mode,
            parsed.ssl_root_cert.as_ref(),
        )
    }

    /// Create a connection pool from a PostgreSQL connection URL with explicit pool settings.
    ///
    /// The URL is parsed and validated exactly like [`Self::from_url`] (same query parameters,
    /// TLS selection, and errors). In addition:
    /// - `pool_config` sets the pool's `max_size`, `timeouts` (`wait`, `create`, `recycle`), and
    ///   `queue_mode`. Start from `PoolConfig::default()` or `PoolConfig::new(max_size)` to keep
    ///   the `deadpool-postgres` defaults for the fields you do not set. `max_size` must be at
    ///   least 1: a pool of 0 connections would accept the configuration and then never hand out
    ///   a connection, so `0` returns [`Error::InvalidPoolConfig`] ([`Self::from_config`] does
    ///   not check this). Also set `timeouts.wait` in
    ///   production, so a saturated pool returns a timeout error instead of waiting forever.
    /// - `manager_config` sets the [`RecyclingMethod`] used when a connection is handed out
    ///   again. `ManagerConfig::default()` is [`RecyclingMethod::Fast`], the same as
    ///   [`Self::from_url`].
    ///
    /// Note that [`RecyclingMethod::Clean`] runs session-level statements (`RESET ALL`,
    /// `pg_advisory_unlock_all()`, `DISCARD TEMP`, ...) on every checkout, which is not
    /// supported behind transaction-pooling proxies such as PgBouncer (`pool_mode = transaction`).
    /// A [`RecyclingMethod::Custom`] query must not contain `DISCARD ALL` or `DEALLOCATE`: they
    /// drop the server-side prepared statements while the statement cache still holds them, so
    /// every later cache hit fails with `prepared statement ... does not exist` (SQLSTATE
    /// `26000`, which is not retried automatically).
    ///
    /// Read the effective settings back with [`Self::max_size`], [`Self::timeouts`], and
    /// [`Self::recycling_method`] / [`Self::manager_config`].
    ///
    /// # Example
    ///
    /// ```
    /// use conservator::PooledConnection;
    /// use deadpool_postgres::{ManagerConfig, PoolConfig, RecyclingMethod, Timeouts};
    /// use std::time::Duration;
    ///
    /// let mut pool_config = PoolConfig::new(16);
    /// pool_config.timeouts = Timeouts {
    ///     wait: Some(Duration::from_secs(5)),
    ///     create: Some(Duration::from_secs(5)),
    ///     recycle: Some(Duration::from_secs(1)),
    /// };
    /// let manager_config = ManagerConfig {
    ///     recycling_method: RecyclingMethod::Verified,
    /// };
    ///
    /// // Building the pool does not connect; connections are opened on first use.
    /// let pool = PooledConnection::from_url_with_pool_config(
    ///     "postgres://user:pass@localhost:5432/dbname",
    ///     pool_config,
    ///     manager_config,
    /// )
    /// .unwrap();
    /// assert_eq!(pool.max_size(), 16);
    /// assert_eq!(pool.timeouts().wait, Some(Duration::from_secs(5)));
    /// assert_eq!(pool.recycling_method(), Some(&RecyclingMethod::Verified));
    /// ```
    pub fn from_url_with_pool_config(
        url: &str,
        pool_config: PoolConfig,
        manager_config: ManagerConfig,
    ) -> Result<Self, Error> {
        if pool_config.max_size == 0 {
            return Err(Error::InvalidPoolConfig(
                "max_size must be at least 1: a pool of 0 connections never hands one out"
                    .to_string(),
            ));
        }
        let mut parsed = parse_url_to_config(url)?;
        parsed.config.pool = Some(pool_config);
        parsed.config.manager = Some(manager_config);
        Self::create_pool_for_ssl_mode(
            parsed.config,
            &parsed.pg_extras,
            parsed.ssl_mode,
            parsed.ssl_root_cert.as_ref(),
        )
    }

    /// Create a connection pool from a PostgreSQL connection URL and a custom TLS connector.
    ///
    /// Parses host (including IPv6 literals such as `[::1]`), port, percent-decoded credentials
    /// (`user`, `password`) and database name, and supported `libpq` query parameters (`sslmode`,
    /// `sslrootcert`, `sslnegotiation`, `channel_binding`, `application_name`,
    /// `fallback_application_name`, `options`, `connect_timeout`, `tcp_user_timeout`,
    /// `keepalives`, `keepalives_idle`, `keepalives_interval`, `keepalives_count` /
    /// `keepalives_retries`, `target_session_attrs`, `load_balance_hosts`, `hostaddr`, `user`,
    /// `password`, `dbname`, `port`, `gssencmode=disable`, `sslsni=1`) from `url` and configures
    /// the pool with the provided `tls` connector. Certificate verification is controlled entirely
    /// by `tls` (so `sslrootcert` is accepted during URL parsing without enforcing `from_url`'s
    /// `sslrootcert` + `sslmode` pairing rules; non-lowercase or unknown query parameter keys,
    /// unsupported `libpq` parameters such as `sslcert`/`sslkey`/`host`/`service`, and invalid
    /// parameter values still return [`Error::UrlParse`]).
    ///
    /// When building a custom `rustls::ClientConfig`, prefer `ClientConfig::builder_with_provider`
    /// so it does not rely on rustls' process-default `CryptoProvider`, which `ClientConfig::builder()`
    /// cannot determine (and panics) when both `ring` and `aws_lc_rs` are enabled in the final
    /// binary and no default was installed.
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
        Self::from_config_with_tls_and_extras(parsed.config, &parsed.pg_extras, tls)
    }

    /// Create a connection pool from a `deadpool_postgres::Config`.
    ///
    /// Respects `config.ssl_mode`:
    /// - `None` and `Some(SslMode::Disable)` always use `NoTls` (enabling a TLS feature is purely
    ///   additive when `ssl_mode` is omitted).
    /// - With `tls-rustls` or `tls-rustls-ring` enabled, `Some(SslMode::Prefer)` and `Some(SslMode::Require)` use
    ///   `rustls` without certificate verification (matching `libpq`). Because
    ///   `deadpool_postgres::SslMode` has no `VerifyCa`/`VerifyFull` variants, use
    ///   [`Self::from_url`] (with `sslmode=verify-full`) or [`Self::from_config_with_tls`] for
    ///   verified TLS in production.
    /// - Without a TLS feature, `None`, `Disable`, and `Prefer` use `NoTls`, while `Require`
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
        let ssl_mode = match config.ssl_mode {
            None => None,
            Some(deadpool_postgres::SslMode::Disable) => Some(SslMode::Disable),
            Some(deadpool_postgres::SslMode::Prefer) => Some(SslMode::Prefer),
            Some(deadpool_postgres::SslMode::Require) => Some(SslMode::Require),
            Some(other) => {
                return Err(Error::Tls(format!(
                    "unsupported deadpool_postgres::SslMode variant {:?}; \
                     use `from_url` or `from_config_with_tls` instead",
                    other
                )));
            }
        };
        Self::create_pool_for_ssl_mode(config, &PgConfigExtras::default(), ssl_mode, None)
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
        Self::from_config_with_tls_and_extras(config, &PgConfigExtras::default(), tls)
    }

    fn from_config_with_tls_and_extras<T>(
        config: Config,
        pg_extras: &PgConfigExtras,
        tls: T,
    ) -> Result<Self, Error>
    where
        T: MakeTlsConnect<Socket> + Clone + Sync + Send + 'static,
        T::Stream: Sync + Send,
        T::TlsConnect: Sync + Send,
        <T::TlsConnect as TlsConnect<Socket>>::Future: Send,
    {
        let pg_config = build_pg_config_with_extras(&config, pg_extras)?;
        let manager_config = config.get_manager_config();
        let manager =
            deadpool_postgres::Manager::from_config(pg_config, tls, manager_config.clone());
        let pool = Pool::builder(manager)
            .config(config.get_pool_config())
            .runtime(Runtime::Tokio1)
            .build()
            .map_err(deadpool_postgres::CreatePoolError::Build)?;
        Ok(Self {
            pool,
            manager_config: Some(Arc::new(manager_config)),
            statement_cache_enabled: true,
            statement_cache_capacity: DEFAULT_STATEMENT_CACHE_CAPACITY,
            statement_cache_lru: Arc::new(StatementCacheLruRegistry::new()),
        })
    }

    /// Enable or disable per-connection prepared statement caching (`prepare_cached`).
    ///
    /// Statement caching is **enabled by default** (`true`) with a bounded per-connection
    /// LRU cache (default capacity: [`DEFAULT_STATEMENT_CACHE_CAPACITY`], configurable via
    /// [`Self::with_statement_cache_capacity`]). When a connection's cache exceeds its
    /// capacity, the least-recently-used statement is evicted and closed on the PostgreSQL
    /// server.
    ///
    /// **Effect of disabling (`false`):**
    /// - Every parameterized query prepares a fresh statement, executes it, and immediately
    ///   closes it on drop without storing it in the connection's `StatementCache`.
    /// - Server-side prepared statements do not accumulate on the connection, and queries
    ///   will never hit stale cached plans after DDL changes.
    ///
    /// **PgBouncer and transaction-mode poolers:**
    /// - Disabling this cache does **not** make `conservator` compatible with PgBouncer
    ///   `pool_mode = transaction` when `max_prepared_statements = 0`, because
    ///   `tokio-postgres` still uses named server-side prepared statements for parameterized
    ///   queries.
    /// - For PgBouncer transaction pooling, use **PgBouncer ≥ 1.21 with
    ///   `max_prepared_statements > 0`** (where statement caching can remain enabled), or
    ///   use **session pooling (`pool_mode = session`)**.
    ///
    /// **Automatic recovery after DDL (`0A000`):**
    /// - When caching is enabled and a query executed on [`Connection`] / [`PooledConnection`]
    ///   fails with PostgreSQL SQLSTATE `0A000` from `RevalidateCachedQuery`
    ///   (`cached plan must not change result type`, matched independently of `lc_messages`),
    ///   `conservator` automatically evicts that stale statement and retries the query once.
    /// - Inside a [`Transaction`] (started via [`Connection::begin`]), `conservator` evicts
    ///   the stale statement and returns the error without retrying (because PostgreSQL has
    ///   already aborted the transaction). Prefer [`Connection::begin`] over manual raw-SQL
    ///   `BEGIN` on [`Connection`] so transaction errors are never retried inside an aborted
    ///   transaction.
    ///
    /// Note: Because [`PooledConnection`] implements [`Clone`], changing this setting affects
    /// only this handle (and connections subsequently checked out from it), not other clones.
    pub fn with_statement_cache(mut self, enabled: bool) -> Self {
        self.statement_cache_enabled = enabled;
        self
    }

    /// Set whether per-connection prepared statement caching is enabled for this handle.
    ///
    /// Does not affect other cloned [`PooledConnection`] handles. See
    /// [`Self::with_statement_cache`] for details on caching behavior and PgBouncer
    /// compatibility.
    pub fn set_statement_cache(&mut self, enabled: bool) {
        self.statement_cache_enabled = enabled;
    }

    /// Return whether per-connection prepared statement caching is enabled.
    pub fn statement_cache_enabled(&self) -> bool {
        self.statement_cache_enabled
    }

    /// Configure the per-connection LRU prepared statement cache capacity (builder style).
    ///
    /// Defaults to [`DEFAULT_STATEMENT_CACHE_CAPACITY`] (256). When a connection caches more
    /// than `capacity` distinct SQL strings, the least-recently-used statement is evicted
    /// and closed on the PostgreSQL server. Setting `capacity` to `0` disables caching.
    ///
    /// Note: Applies to this [`PooledConnection`] handle (and connections subsequently checked
    /// out from it), not other clones.
    ///
    /// # Example
    ///
    /// ```
    /// use conservator::{DEFAULT_STATEMENT_CACHE_CAPACITY, PooledConnection};
    ///
    /// let pool = PooledConnection::from_url("postgres://u:p@localhost:5432/db")
    ///     .unwrap()
    ///     .with_statement_cache_capacity(128);
    /// assert_eq!(pool.statement_cache_capacity(), 128);
    /// assert_eq!(DEFAULT_STATEMENT_CACHE_CAPACITY, 256);
    /// ```
    pub fn with_statement_cache_capacity(mut self, capacity: usize) -> Self {
        self.statement_cache_capacity = capacity;
        self
    }

    /// Set the per-connection LRU prepared statement cache capacity for this handle.
    ///
    /// Setting `capacity` to `0` disables caching. Does not affect other cloned
    /// [`PooledConnection`] handles.
    pub fn set_statement_cache_capacity(&mut self, capacity: usize) {
        self.statement_cache_capacity = capacity;
    }

    /// Return the configured per-connection LRU prepared statement cache capacity.
    pub fn statement_cache_capacity(&self) -> usize {
        self.statement_cache_capacity
    }

    /// Clear all cached prepared statements across every connection managed by the
    /// underlying shared pool, queuing server-side `Close` for all evicted statements.
    ///
    /// Useful after running DDL / schema migrations on an existing pool. Because cloned
    /// [`PooledConnection`] handles share the same underlying `deadpool_postgres::Pool`,
    /// calling this clears cached statements across all clones and pooled connections.
    ///
    /// Note: Clears LRU tracking keys before clearing `deadpool-postgres`'s statement caches so
    /// queries prepared concurrently during the clear window cannot leak past the LRU capacity
    /// bound; if another task prepares a statement in the narrow window between the two steps,
    /// LRU tracking self-heals on the next cache empty check.
    pub fn clear_statement_cache(&self) {
        self.statement_cache_lru.clear();
        self.pool.manager().statement_caches.clear();
    }

    #[cfg(any(feature = "tls-rustls", feature = "tls-rustls-ring"))]
    fn create_pool_for_ssl_mode(
        config: Config,
        pg_extras: &PgConfigExtras,
        ssl_mode: Option<SslMode>,
        ssl_root_cert: Option<&SslRootCert>,
    ) -> Result<Self, Error> {
        let (effective_mode, pem_path) = validate_ssl_mode_and_root_cert(ssl_mode, ssl_root_cert)?;
        match (effective_mode, pem_path) {
            (None, None) | (Some(SslMode::Disable), _) => {
                Self::from_config_with_tls_and_extras(config, pg_extras, NoTls)
            }
            (None, Some(_)) => Err(Error::Tls(
                "sslrootcert requires an explicit sslmode (require, verify-ca, or verify-full)"
                    .to_string(),
            )),
            (Some(SslMode::Prefer), _) | (Some(SslMode::Require), None) => {
                let tls = build_rustls_no_verify_connector()?;
                Self::from_config_with_tls_and_extras(config, pg_extras, tls)
            }
            (Some(SslMode::Require | SslMode::VerifyCa), Some(path)) => {
                let tls = build_rustls_verify_ca_connector(path.as_path())?;
                Self::from_config_with_tls_and_extras(config, pg_extras, tls)
            }
            (Some(SslMode::VerifyCa), None) => unreachable!("validated above"),
            (Some(SslMode::VerifyFull), path) => {
                let tls = build_rustls_verify_full_connector(path.map(PathBuf::as_path))?;
                Self::from_config_with_tls_and_extras(config, pg_extras, tls)
            }
        }
    }

    #[cfg(not(any(feature = "tls-rustls", feature = "tls-rustls-ring")))]
    fn create_pool_for_ssl_mode(
        config: Config,
        pg_extras: &PgConfigExtras,
        ssl_mode: Option<SslMode>,
        ssl_root_cert: Option<&SslRootCert>,
    ) -> Result<Self, Error> {
        let (effective_mode, pem_path) = validate_ssl_mode_and_root_cert(ssl_mode, ssl_root_cert)?;
        match (effective_mode, pem_path) {
            (None, None) | (Some(SslMode::Disable | SslMode::Prefer), _) => {
                Self::from_config_with_tls_and_extras(config, pg_extras, NoTls)
            }
            (None, Some(_)) => Err(Error::Tls(
                "sslrootcert requires TLS support; enable the `tls-rustls` (or `tls-rustls-ring`) \
                 feature or use `from_url_with_tls` / `from_config_with_tls`"
                    .to_string(),
            )),
            (Some(SslMode::Require), _) => Err(Error::Tls(
                "sslmode=require requires TLS support; enable the `tls-rustls` (or `tls-rustls-ring`) \
                 feature or use `from_url_with_tls` / `from_config_with_tls`"
                    .to_string(),
            )),
            (Some(SslMode::VerifyCa), _) => Err(Error::Tls(
                "sslmode=verify-ca requires TLS support; enable the `tls-rustls` (or `tls-rustls-ring`) \
                 feature or use `from_url_with_tls` / `from_config_with_tls`"
                    .to_string(),
            )),
            (Some(SslMode::VerifyFull), _) => Err(Error::Tls(
                "sslmode=verify-full requires TLS support; enable the `tls-rustls` (or `tls-rustls-ring`) \
                 feature or use `from_url_with_tls` / `from_config_with_tls`"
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

    /// Return the pool's current maximum number of connections.
    ///
    /// This is the configured `PoolConfig::max_size` (the `deadpool-postgres` default of twice
    /// the number of logical CPUs when none was given). It is read from the live pool, so it
    /// reflects later `pool().resize(...)` calls, which apply to every clone of this handle, and
    /// is `0` once the pool has been closed (`pool().close()`).
    pub fn max_size(&self) -> usize {
        self.pool.status().max_size
    }

    /// Return the pool's wait, create, and recycle timeouts (`None` means no timeout, the
    /// default).
    pub fn timeouts(&self) -> Timeouts {
        self.pool.timeouts()
    }

    /// Return the `ManagerConfig` the pool was built with.
    ///
    /// Returns `None` for a handle created with `PooledConnection::from(pool)`, because
    /// `deadpool-postgres` does not expose the manager config of an existing pool.
    pub fn manager_config(&self) -> Option<&ManagerConfig> {
        self.manager_config.as_deref()
    }

    /// Return the [`RecyclingMethod`] the pool uses when a connection is handed out again.
    ///
    /// [`Self::from_url`] and [`Self::from_config`] without `config.manager` use
    /// [`RecyclingMethod::Fast`]. Returns `None` for a handle created with
    /// `PooledConnection::from(pool)` (see [`Self::manager_config`]).
    pub fn recycling_method(&self) -> Option<&RecyclingMethod> {
        self.manager_config().map(|config| &config.recycling_method)
    }

    /// 获取一个连接
    ///
    /// 返回一个 `Connection`，连接在使用完毕后会自动归还到连接池。
    ///
    /// Note: Queries on [`Connection`] and [`Transaction`] touch only that connection's own
    /// per-connection LRU mutex. Calling [`Executor`] methods directly on [`PooledConnection`]
    /// checks out a connection via `get()` on every query, which takes a shared `RwLock` read
    /// lock on the pool's LRU registry (scanning at most `pool.max_size` entries).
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
        let conn_lru = self
            .statement_cache_lru
            .get_or_register(&client.statement_cache);
        Ok(Connection {
            client,
            statement_cache_enabled: self.statement_cache_enabled,
            statement_cache_capacity: self.statement_cache_capacity,
            conn_lru,
        })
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

/// Wrap an existing `deadpool_postgres::Pool` in a [`PooledConnection`].
///
/// Note: Each `PooledConnection::from(pool)` call creates an independent per-handle LRU
/// tracking registry. To share a single LRU tracker across handles pointing to the same
/// pool, clone an existing [`PooledConnection`] (`PooledConnection::clone()`) instead of
/// calling `PooledConnection::from(pool.clone())` repeatedly.
impl From<Pool> for PooledConnection {
    fn from(pool: Pool) -> Self {
        Self {
            pool,
            manager_config: None,
            statement_cache_enabled: true,
            statement_cache_capacity: DEFAULT_STATEMENT_CACHE_CAPACITY,
            statement_cache_lru: Arc::new(StatementCacheLruRegistry::new()),
        }
    }
}

/// 数据库连接
///
/// 封装了从连接池获取的客户端连接
pub struct Connection {
    client: deadpool_postgres::Client,
    statement_cache_enabled: bool,
    statement_cache_capacity: usize,
    conn_lru: Arc<ConnectionLru>,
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
        Ok(Transaction {
            inner: tx,
            statement_cache_enabled: self.statement_cache_enabled,
            statement_cache_capacity: self.statement_cache_capacity,
            conn_lru: Arc::clone(&self.conn_lru),
        })
    }

    /// Override whether prepared statement caching is enabled for this connection.
    ///
    /// Any [`Transaction`] subsequently created from this connection inherits this setting.
    pub fn with_statement_cache(mut self, enabled: bool) -> Self {
        self.statement_cache_enabled = enabled;
        self
    }

    /// Set whether prepared statement caching is enabled for this connection.
    pub fn set_statement_cache(&mut self, enabled: bool) {
        self.statement_cache_enabled = enabled;
    }

    /// Return whether prepared statement caching is enabled for this connection.
    pub fn statement_cache_enabled(&self) -> bool {
        self.statement_cache_enabled
    }

    /// Override the per-connection LRU prepared statement cache capacity for this connection.
    ///
    /// Any [`Transaction`] subsequently created from this connection inherits this setting.
    /// Setting `capacity` to `0` disables caching.
    pub fn with_statement_cache_capacity(mut self, capacity: usize) -> Self {
        self.statement_cache_capacity = capacity;
        self
    }

    /// Set the per-connection LRU prepared statement cache capacity for this connection.
    pub fn set_statement_cache_capacity(&mut self, capacity: usize) {
        self.statement_cache_capacity = capacity;
    }

    /// Return the configured per-connection LRU prepared statement cache capacity.
    pub fn statement_cache_capacity(&self) -> usize {
        self.statement_cache_capacity
    }

    fn use_statement_cache(&self) -> bool {
        self.statement_cache_enabled && self.statement_cache_capacity > 0
    }

    async fn prepare_cached_lru(&self, query: &str) -> Result<tokio_postgres::Statement, Error> {
        self.conn_lru
            .sync_if_cache_empty(&self.client.statement_cache);
        let stmt = self.client.prepare_cached(query).await?;
        self.conn_lru.record_and_evict(
            &self.client.statement_cache,
            query,
            self.statement_cache_capacity,
        );
        Ok(stmt)
    }

    fn evict_cached_statement(&self, query: &str) {
        self.conn_lru.remove(&self.client.statement_cache, query);
    }

    /// 获取底层 client 引用
    ///
    /// Note: Using the raw `deadpool_postgres::Client` directly as an [`Executor`] always
    /// calls `prepare_cached` without toggle, LRU eviction, or automatic `0A000` retry.
    pub fn client(&self) -> &deadpool_postgres::Client {
        &self.client
    }

    /// 获取底层 client 可变引用
    ///
    /// Note: Using the raw `deadpool_postgres::Client` directly as an [`Executor`] always
    /// calls `prepare_cached` without toggle, LRU eviction, or automatic `0A000` retry.
    pub fn client_mut(&mut self) -> &mut deadpool_postgres::Client {
        &mut self.client
    }

    /// Take this connection out of the pool for good instead of returning it.
    ///
    /// A dropped [`Connection`] goes back to the pool and is handed to the next caller of
    /// [`PooledConnection::get`]. `discard` takes it out of the pool
    /// (`deadpool::managed::Object::take`) and drops it:
    ///
    /// - **The pool slot is free at once** and the connection is never handed out again: the
    ///   pool's `status().size` drops by one, and a later `get()` opens a new connection.
    /// - **The session ends only once no reply is pending on it.** With nothing in flight, the
    ///   connection is closed right away and PostgreSQL rolls back any transaction still open
    ///   on it. If a statement is still awaiting its reply (such as a `COMMIT` whose wait was
    ///   abandoned), the socket stays open in the background until that reply arrives or the
    ///   connection fails, and the server completes that statement normally: **a `COMMIT`
    ///   that timed out may still be applied**, so treat its outcome as unknown, never as
    ///   rolled back.
    /// - Until such a session ends, the process may hold more server connections than the
    ///   pool's `max_size`.
    ///
    /// Use it when the session must not be reused: for example a `COMMIT` that got no reply
    /// in time, whose outcome is unknown and which the server may still be working on; the
    /// next caller would otherwise wait on that work, or inherit a session in an unknown state.
    ///
    /// A [`Transaction`] borrows the connection, so it must be finished (committed, rolled
    /// back, dropped, or its `commit()` / `rollback()` future dropped) before `discard` can be
    /// called; dropping an unfinished transaction queues a `ROLLBACK`, and the session then
    /// ends once that is answered.
    ///
    /// # Example
    ///
    /// ```no_run
    /// use std::time::Duration;
    ///
    /// use conservator::{Error, PooledConnection};
    ///
    /// # async fn example(pool: &PooledConnection) -> Result<(), Error> {
    /// let mut conn = pool.get().await?;
    /// let tx = conn.begin().await?;
    /// // ... statements on `tx` ...
    /// let outcome = tokio::time::timeout(Duration::from_secs(5), tx.commit()).await;
    /// match outcome {
    ///     Ok(committed) => committed?,
    ///     Err(_elapsed) => {
    ///         // No reply to COMMIT: it may still be applied. Never hand this session to the
    ///         // next caller, and report the outcome as unknown (not as rolled back).
    ///         conn.discard();
    ///     }
    /// }
    /// # Ok(())
    /// # }
    /// ```
    ///
    /// The borrow rules enforce the order: discarding while a transaction is alive does not
    /// compile.
    ///
    /// ```compile_fail
    /// # async fn example(pool: &conservator::PooledConnection) -> Result<(), conservator::Error> {
    /// let mut conn = pool.get().await?;
    /// let tx = conn.begin().await?;
    /// conn.discard(); // `conn` is still borrowed by `tx`
    /// tx.commit().await?;
    /// # Ok(())
    /// # }
    /// ```
    pub fn discard(self) {
        // The per-connection statement cache tracker holds only a weak reference to this
        // client's cache, and the pool registry prunes it once the client is gone.
        drop(deadpool_postgres::Object::take(self.client));
    }
}

/// 数据库事务
///
/// 封装了 PostgreSQL 事务，带有明确的生命周期
pub struct Transaction<'a> {
    inner: deadpool_postgres::Transaction<'a>,
    statement_cache_enabled: bool,
    statement_cache_capacity: usize,
    conn_lru: Arc<ConnectionLru>,
}

impl fmt::Debug for Transaction<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Transaction").finish_non_exhaustive()
    }
}

impl<'a> Transaction<'a> {
    /// Return whether prepared statement caching is enabled for this transaction.
    pub fn statement_cache_enabled(&self) -> bool {
        self.statement_cache_enabled
    }

    /// Return the per-connection LRU prepared statement cache capacity inherited by this transaction.
    pub fn statement_cache_capacity(&self) -> usize {
        self.statement_cache_capacity
    }

    fn use_statement_cache(&self) -> bool {
        self.statement_cache_enabled && self.statement_cache_capacity > 0
    }

    async fn prepare_cached_lru(&self, query: &str) -> Result<tokio_postgres::Statement, Error> {
        self.conn_lru
            .sync_if_cache_empty(&self.inner.statement_cache);
        let stmt = self.inner.prepare_cached(query).await?;
        self.conn_lru.record_and_evict(
            &self.inner.statement_cache,
            query,
            self.statement_cache_capacity,
        );
        Ok(stmt)
    }

    fn evict_cached_statement(&self, query: &str) {
        self.conn_lru.remove(&self.inner.statement_cache, query);
    }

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
        Ok(Transaction {
            inner: sp,
            statement_cache_enabled: self.statement_cache_enabled,
            statement_cache_capacity: self.statement_cache_capacity,
            conn_lru: Arc::clone(&self.conn_lru),
        })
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
        Ok(Transaction {
            inner: sp,
            statement_cache_enabled: self.statement_cache_enabled,
            statement_cache_capacity: self.statement_cache_capacity,
            conn_lru: Arc::clone(&self.conn_lru),
        })
    }

    /// 获取底层事务引用
    ///
    /// Note: Using the raw `deadpool_postgres::Transaction` directly as an [`Executor`]
    /// always calls `prepare_cached` without toggle, LRU eviction, or automatic `0A000`
    /// stale-statement eviction.
    pub fn inner(&self) -> &deadpool_postgres::Transaction<'a> {
        &self.inner
    }

    /// Get a mutable reference to the underlying `deadpool_postgres::Transaction`.
    ///
    /// Note: calling `savepoint()` directly on the underlying `deadpool_postgres::Transaction`
    /// bypasses `conservator`'s savepoint identifier quoting and validation, and using it
    /// directly as an [`Executor`] always caches statements without toggle or LRU eviction.
    /// Prefer [`Transaction::savepoint`] or [`Transaction::transaction`].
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
        if self.use_statement_cache() {
            let stmt = self.prepare_cached_lru(query).await?;
            match GenericClient::execute(client, &stmt, params).await {
                Ok(n) => Ok(n),
                Err(err) if is_cached_plan_changed_error(&err) => {
                    drop(stmt);
                    self.evict_cached_statement(query);
                    let fresh_stmt = self.prepare_cached_lru(query).await?;
                    GenericClient::execute(client, &fresh_stmt, params)
                        .await
                        .map_err(Error::from)
                }
                Err(err) => Err(Error::from(err)),
            }
        } else {
            GenericClient::execute(client, query, params)
                .await
                .map_err(Error::from)
        }
    }

    async fn query_one(&self, query: &str, params: &[&(dyn ToSql + Sync)]) -> Result<Row, Error> {
        use std::ops::Deref;
        use tokio_postgres::GenericClient;
        let client: &tokio_postgres::Client = self.client.deref();
        if self.use_statement_cache() {
            let stmt = self.prepare_cached_lru(query).await?;
            match GenericClient::query_one(client, &stmt, params).await {
                Ok(row) => Ok(row),
                Err(err) if is_cached_plan_changed_error(&err) => {
                    drop(stmt);
                    self.evict_cached_statement(query);
                    let fresh_stmt = self.prepare_cached_lru(query).await?;
                    GenericClient::query_one(client, &fresh_stmt, params)
                        .await
                        .map_err(Error::from)
                }
                Err(err) => Err(Error::from(err)),
            }
        } else {
            GenericClient::query_one(client, query, params)
                .await
                .map_err(Error::from)
        }
    }

    async fn query(&self, query: &str, params: &[&(dyn ToSql + Sync)]) -> Result<Vec<Row>, Error> {
        use std::ops::Deref;
        use tokio_postgres::GenericClient;
        let client: &tokio_postgres::Client = self.client.deref();
        if self.use_statement_cache() {
            let stmt = self.prepare_cached_lru(query).await?;
            match GenericClient::query(client, &stmt, params).await {
                Ok(rows) => Ok(rows),
                Err(err) if is_cached_plan_changed_error(&err) => {
                    drop(stmt);
                    self.evict_cached_statement(query);
                    let fresh_stmt = self.prepare_cached_lru(query).await?;
                    GenericClient::query(client, &fresh_stmt, params)
                        .await
                        .map_err(Error::from)
                }
                Err(err) => Err(Error::from(err)),
            }
        } else {
            GenericClient::query(client, query, params)
                .await
                .map_err(Error::from)
        }
    }

    async fn query_scalar<T>(&self, query: &str, params: &[&(dyn ToSql + Sync)]) -> Result<T, Error>
    where
        T: for<'r> FromSql<'r>,
    {
        let row = self
            .query_opt(query, params)
            .await?
            .ok_or(Error::RowNotFound)?;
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
        let rows = if self.use_statement_cache() {
            let stmt = self.prepare_cached_lru(query).await?;
            match GenericClient::query(client, &stmt, params).await {
                Ok(rows) => rows,
                Err(err) if is_cached_plan_changed_error(&err) => {
                    drop(stmt);
                    self.evict_cached_statement(query);
                    let fresh_stmt = self.prepare_cached_lru(query).await?;
                    GenericClient::query(client, &fresh_stmt, params).await?
                }
                Err(err) => return Err(Error::from(err)),
            }
        } else {
            GenericClient::query(client, query, params).await?
        };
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
        if self.use_statement_cache() {
            let stmt = self.prepare_cached_lru(query).await?;
            match GenericClient::execute(tx, &stmt, params).await {
                Ok(n) => Ok(n),
                Err(err) if is_cached_plan_changed_error(&err) => {
                    drop(stmt);
                    self.evict_cached_statement(query);
                    Err(Error::from(err))
                }
                Err(err) => Err(Error::from(err)),
            }
        } else {
            GenericClient::execute(tx, query, params)
                .await
                .map_err(Error::from)
        }
    }

    async fn query_one(&self, query: &str, params: &[&(dyn ToSql + Sync)]) -> Result<Row, Error> {
        use std::ops::Deref;
        use tokio_postgres::GenericClient;
        let tx: &tokio_postgres::Transaction<'_> = self.inner.deref();
        if self.use_statement_cache() {
            let stmt = self.prepare_cached_lru(query).await?;
            match GenericClient::query_one(tx, &stmt, params).await {
                Ok(row) => Ok(row),
                Err(err) if is_cached_plan_changed_error(&err) => {
                    drop(stmt);
                    self.evict_cached_statement(query);
                    Err(Error::from(err))
                }
                Err(err) => Err(Error::from(err)),
            }
        } else {
            GenericClient::query_one(tx, query, params)
                .await
                .map_err(Error::from)
        }
    }

    async fn query(&self, query: &str, params: &[&(dyn ToSql + Sync)]) -> Result<Vec<Row>, Error> {
        use std::ops::Deref;
        use tokio_postgres::GenericClient;
        let tx: &tokio_postgres::Transaction<'_> = self.inner.deref();
        if self.use_statement_cache() {
            let stmt = self.prepare_cached_lru(query).await?;
            match GenericClient::query(tx, &stmt, params).await {
                Ok(rows) => Ok(rows),
                Err(err) if is_cached_plan_changed_error(&err) => {
                    drop(stmt);
                    self.evict_cached_statement(query);
                    Err(Error::from(err))
                }
                Err(err) => Err(Error::from(err)),
            }
        } else {
            GenericClient::query(tx, query, params)
                .await
                .map_err(Error::from)
        }
    }

    async fn query_scalar<T>(&self, query: &str, params: &[&(dyn ToSql + Sync)]) -> Result<T, Error>
    where
        T: for<'r> FromSql<'r>,
    {
        let row = self
            .query_opt(query, params)
            .await?
            .ok_or(Error::RowNotFound)?;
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
        let rows = if self.use_statement_cache() {
            let stmt = self.prepare_cached_lru(query).await?;
            match GenericClient::query(tx, &stmt, params).await {
                Ok(rows) => rows,
                Err(err) if is_cached_plan_changed_error(&err) => {
                    drop(stmt);
                    self.evict_cached_statement(query);
                    return Err(Error::from(err));
                }
                Err(err) => return Err(Error::from(err)),
            }
        } else {
            GenericClient::query(tx, query, params).await?
        };
        crate::executor::handle_query_opt(tx, query, params, rows).await
    }
}

impl<'a> TransactionalExecutor for Transaction<'a> {}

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
             &application_name=my_app&connect_timeout=15",
        )
        .unwrap();

        assert_eq!(parsed.config.host.as_deref(), Some("db.example.com"));
        assert_eq!(parsed.config.port, Some(5433));
        assert_eq!(parsed.config.user.as_deref(), Some("alice"));
        assert_eq!(parsed.config.password.as_deref(), Some("secret"));
        assert_eq!(parsed.config.dbname.as_deref(), Some("app_db"));
        assert_eq!(parsed.ssl_mode, Some(SslMode::VerifyFull));
        assert_eq!(
            parsed.ssl_root_cert,
            Some(SslRootCert::Path(PathBuf::from("/etc/ssl/ca.pem")))
        );
        assert_eq!(
            parsed.config.ssl_mode,
            Some(deadpool_postgres::SslMode::Require)
        );
        assert_eq!(parsed.config.application_name.as_deref(), Some("my_app"));
        assert_eq!(parsed.config.connect_timeout, Some(Duration::from_secs(15)));
    }

    #[test]
    fn test_parse_url_percent_decodes_user_password_and_dbname() {
        let parsed = parse_url_to_config(
            "postgres://alice%40corp:p%40ss%25w0rd%3A1%2F2%233%3F4+5%206@localhost:5432/my%20db%2Fprod",
        )
        .unwrap();
        assert_eq!(parsed.config.user.as_deref(), Some("alice@corp"));
        assert_eq!(
            parsed.config.password.as_deref(),
            Some("p@ss%w0rd:1/2#3?4+5 6")
        );
        assert_eq!(parsed.config.dbname.as_deref(), Some("my db/prod"));

        // UTF-8 percent-encoded credentials and empty password (normalized to None by WHATWG URL)
        let utf8 = parse_url_to_config("postgres://user%C3%BC:@localhost:5432/db%C3%A9").unwrap();
        assert_eq!(utf8.config.user.as_deref(), Some("userü"));
        assert_eq!(utf8.config.password.as_deref(), None);
        assert_eq!(utf8.config.dbname.as_deref(), Some("dbé"));

        // Malformed escapes, NUL byte, and invalid UTF-8 fail with UrlParse without leaking secrets
        for bad_url in [
            "postgres://alice:secret%ZZ@localhost:5432/db",
            "postgres://alice:secret%2@localhost:5432/db",
            "postgres://alice:secret%00@localhost:5432/db",
            "postgres://alice:secret%FF@localhost:5432/db",
            "postgres://bad%ZZ@localhost:5432/db",
            "postgres://alice:pw@localhost:5432/bad%ZZ",
        ] {
            let err = parse_url_to_config(bad_url)
                .expect_err("malformed percent-encoding must fail with UrlParse");
            assert!(
                matches!(err, Error::UrlParse(_)),
                "expected UrlParse for {bad_url}, got {err:?}"
            );
            assert!(
                !err.to_string().contains("secret"),
                "UrlParse error must not leak password material: {err}"
            );
        }
    }

    #[test]
    fn test_parse_url_rejects_non_lowercase_and_unknown_query_keys() {
        // Case variants of known keys must fail closed (never silently downgrade to NoTls)
        for (bad_key, expected_lower) in [
            ("SSLMODE=verify-full", "sslmode"),
            ("sslMode=require", "sslmode"),
            ("SslRootCert=system", "sslrootcert"),
            ("SSLNEGOTIATION=direct", "sslnegotiation"),
            ("Channel_Binding=require", "channel_binding"),
            ("Connect_Timeout=5", "connect_timeout"),
            ("Application_Name=app", "application_name"),
            ("SSLCERT=/tmp/c.pem", "sslcert"),
            ("HOST=/var/run/postgresql", "host"),
        ] {
            let url = format!("postgres://alice:secret@localhost:5432/app_db?{bad_key}");
            let err = parse_url_to_config(&url)
                .expect_err("non-lowercase known query parameter must be rejected");
            let msg = err.to_string();
            assert!(
                matches!(err, Error::UrlParse(_))
                    && msg.contains("case-sensitive")
                    && msg.contains(expected_lower),
                "expected case-sensitivity UrlParse mentioning '{expected_lower}' for {bad_key}, got: {msg}"
            );
        }

        // Completely unknown / misspelled query parameters fail closed with a distinct error
        for unknown in ["ssl_mode=verify-full", "unknown=ignored"] {
            let url = format!("postgres://alice:secret@localhost:5432/app_db?{unknown}");
            let err = parse_url_to_config(&url)
                .expect_err("unknown query parameter must fail closed with UrlParse");
            let msg = err.to_string();
            assert!(
                matches!(err, Error::UrlParse(_)) && msg.contains("unrecognized query parameter"),
                "expected unrecognized UrlParse for {unknown}, got: {msg}"
            );
        }

        // Valid libpq parameters not supported by from_url return a distinct libpq-unsupported error
        for unsupported in [
            "passfile=/tmp/.pgpass",
            "service=prod",
            "sslcompression=0",
            "require_auth=scram-sha-256",
            "client_encoding=UTF8",
            "ssl=true",
            "min_protocol_version=3.2",
            "max_protocol_version=3.2",
        ] {
            let url = format!("postgres://alice:secret@localhost:5432/app_db?{unsupported}");
            let err = parse_url_to_config(&url)
                .expect_err("unsupported libpq parameter must fail with distinct UrlParse");
            let msg = err.to_string();
            assert!(
                matches!(err, Error::UrlParse(_))
                    && msg.contains("valid in libpq but not supported"),
                "expected distinct libpq-unsupported UrlParse for {unsupported}, got: {msg}"
            );
        }
    }

    #[test]
    fn test_parse_url_maps_common_libpq_query_params_and_preserves_plus() {
        // Common libpq parameters map to deadpool/tokio-postgres Config and preserve `+` literally
        let parsed = parse_url_to_config(
            "postgres://url_user:url_pw@db.example.com:5432/url_db\
             ?options=-c%20search_path%3Dapp+v2\
             &application_name=my+app\
             &sslrootcert=/etc/ssl/a+b.pem\
             &sslmode=verify-ca\
             &target_session_attrs=read-write\
             &load_balance_hosts=random\
             &keepalives=1\
             &keepalives_idle=30\
             &keepalives_interval=10\
             &keepalives_count=5\
             &tcp_user_timeout=4500\
             &hostaddr=192.0.2.10\
             &gssencmode=disable\
             &sslsni=1",
        )
        .unwrap();

        assert_eq!(
            parsed.config.options.as_deref(),
            Some("-c search_path=app+v2")
        );
        assert_eq!(parsed.config.application_name.as_deref(), Some("my+app"));
        assert_eq!(
            parsed.ssl_root_cert,
            Some(SslRootCert::Path(PathBuf::from("/etc/ssl/a+b.pem")))
        );
        assert_eq!(
            parsed.config.target_session_attrs,
            Some(deadpool_postgres::TargetSessionAttrs::ReadWrite)
        );
        assert_eq!(
            parsed.config.load_balance_hosts,
            Some(deadpool_postgres::LoadBalanceHosts::Random)
        );
        assert_eq!(parsed.config.keepalives, Some(true));
        #[cfg(not(target_arch = "wasm32"))]
        assert_eq!(parsed.config.keepalives_idle, Some(Duration::from_secs(30)));
        assert_eq!(
            parsed.config.hostaddr,
            Some("192.0.2.10".parse::<std::net::IpAddr>().unwrap())
        );

        let pg_cfg = build_pg_config_with_extras(&parsed.config, &parsed.pg_extras).unwrap();
        assert_eq!(pg_cfg.get_options(), Some("-c search_path=app+v2"));
        assert_eq!(pg_cfg.get_application_name(), Some("my+app"));
        assert_eq!(
            pg_cfg.get_target_session_attrs(),
            tokio_postgres::config::TargetSessionAttrs::ReadWrite
        );
        assert_eq!(
            pg_cfg.get_load_balance_hosts(),
            tokio_postgres::config::LoadBalanceHosts::Random
        );
        assert!(pg_cfg.get_keepalives());
        #[cfg(not(target_arch = "wasm32"))]
        {
            assert_eq!(pg_cfg.get_keepalives_idle(), Duration::from_secs(30));
            assert_eq!(
                pg_cfg.get_keepalives_interval(),
                Some(Duration::from_secs(10))
            );
            assert_eq!(pg_cfg.get_keepalives_retries(), Some(5));
        }
        assert_eq!(
            pg_cfg.get_tcp_user_timeout(),
            Some(&Duration::from_millis(4500))
        );

        // target_session_attrs=read-only forwards directly to tokio_postgres::Config
        let ro = parse_url_to_config(
            "postgres://u:p@localhost:5432/db?target_session_attrs=read-only&keepalives=0&keepalives_retries=3",
        )
        .unwrap();
        let ro_pg = build_pg_config_with_extras(&ro.config, &ro.pg_extras).unwrap();
        assert_eq!(
            ro_pg.get_target_session_attrs(),
            tokio_postgres::config::TargetSessionAttrs::ReadOnly
        );
        assert!(!ro_pg.get_keepalives());
        #[cfg(not(target_arch = "wasm32"))]
        assert_eq!(ro_pg.get_keepalives_retries(), Some(3));

        // Query parameters user, password, dbname, port override authority/path (matching libpq),
        // and fallback_application_name applies only when application_name is absent
        let overridden = parse_url_to_config(
            "postgresql://old_u:old_p@localhost:5432/old_db\
             ?user=new%40u&password=p%40ss+1&dbname=new%20db&port=5433\
             &fallback_application_name=fb+app",
        )
        .unwrap();
        assert_eq!(overridden.config.user.as_deref(), Some("new@u"));
        assert_eq!(overridden.config.password.as_deref(), Some("p@ss+1"));
        assert_eq!(overridden.config.dbname.as_deref(), Some("new db"));
        assert_eq!(overridden.config.port, Some(5433));
        assert_eq!(
            overridden.config.application_name.as_deref(),
            Some("fb+app")
        );

        // Explicit application_name takes precedence over fallback_application_name regardless of order
        let app_wins = parse_url_to_config(
            "postgres://u:p@localhost:5432/db?application_name=real&fallback_application_name=fb",
        )
        .unwrap();
        assert_eq!(app_wins.config.application_name.as_deref(), Some("real"));

        // Invalid/unsupported values for gssencmode, sslsni, target_session_attrs, port, load_balance_hosts
        for bad in [
            "gssencmode=require",
            "gssencmode=prefer",
            "sslsni=0",
            "sslsni=2",
            "target_session_attrs=primary",
            "target_session_attrs=bogus",
            "load_balance_hosts=bogus",
            "port=0",
            "port=abc",
            "port=5432,5433",
            "keepalives=yes",
            "hostaddr=not_an_ip",
            "password=secret%ZZ",
        ] {
            let url = format!("postgres://u:p@localhost:5432/db?{bad}");
            let err = parse_url_to_config(&url)
                .expect_err("invalid or unsupported parameter value must return UrlParse");
            assert!(
                matches!(err, Error::UrlParse(_)),
                "expected UrlParse for {bad}, got: {err:?}"
            );
            assert!(
                !err.to_string().contains("secret"),
                "UrlParse must not leak password value: {err}"
            );
        }
    }

    #[test]
    fn test_parse_url_hostaddr_without_host_uses_address_as_host() {
        // Like libpq, hostaddr alone is enough: it becomes the host (also used for TLS
        // verification) instead of leaving deadpool to add its default Unix socket hosts.
        let parsed = parse_url_to_config("postgres:///app_db?hostaddr=192.0.2.10&user=u").unwrap();
        assert_eq!(parsed.config.host.as_deref(), Some("192.0.2.10"));
        let pg_cfg = build_pg_config_with_extras(&parsed.config, &parsed.pg_extras).unwrap();
        assert_eq!(
            pg_cfg.get_hosts(),
            &[tokio_postgres::config::Host::Tcp("192.0.2.10".to_string())]
        );
        assert_eq!(
            pg_cfg.get_hostaddrs(),
            &["192.0.2.10".parse::<std::net::IpAddr>().unwrap()]
        );

        // A host in the authority still wins (hostaddr is only the address to connect to)
        let both =
            parse_url_to_config("postgres://db.example.com/app_db?hostaddr=192.0.2.10").unwrap();
        assert_eq!(both.config.host.as_deref(), Some("db.example.com"));

        // Like libpq, verify-full needs a host name; the explicit mode and the default from
        // sslrootcert=system are both rejected, while modes without a name check still work.
        for query in [
            "hostaddr=192.0.2.10&sslmode=verify-full",
            "hostaddr=192.0.2.10&sslrootcert=system",
            "sslmode=verify-full&sslrootcert=/etc/ssl/ca.pem&hostaddr=192.0.2.10",
        ] {
            let err = parse_url_to_config(&format!("postgres:///app_db?{query}"))
                .expect_err("verify-full without a host name must be rejected");
            assert!(
                matches!(err, Error::UrlParse(_))
                    && err
                        .to_string()
                        .contains("host name must be specified for verify-full"),
                "{query}: {err}"
            );
        }
        for query in [
            "hostaddr=192.0.2.10&sslmode=require",
            "hostaddr=192.0.2.10&sslmode=verify-ca&sslrootcert=/etc/ssl/ca.pem",
            "hostaddr=192.0.2.10&sslmode=prefer",
        ] {
            let parsed = parse_url_to_config(&format!("postgres:///app_db?{query}")).unwrap();
            assert_eq!(parsed.config.host.as_deref(), Some("192.0.2.10"), "{query}");
        }
        assert!(
            parse_url_to_config(
                "postgres://db.example.com/app_db?hostaddr=192.0.2.10&sslmode=verify-full"
            )
            .is_ok()
        );
    }

    #[test]
    fn test_parse_url_percent_decodes_host_and_unix_socket_directory() {
        let socket = parse_url_to_config("postgresql://%2Fvar%2Frun%2Fpostgresql/app_db").unwrap();
        assert_eq!(socket.config.host.as_deref(), Some("/var/run/postgresql"));
        #[cfg(unix)]
        {
            let pg_cfg = build_pg_config_with_extras(&socket.config, &socket.pg_extras).unwrap();
            assert_eq!(
                pg_cfg.get_hosts(),
                &[tokio_postgres::config::Host::Unix(PathBuf::from(
                    "/var/run/postgresql"
                ))]
            );
        }

        // Parsing keeps the requested mode; a TLS mode then fails at connect time because
        // PostgreSQL never offers TLS on Unix sockets (libpq would ignore sslmode here).
        let socket_tls =
            parse_url_to_config("postgresql://%2Fvar%2Frun%2Fpostgresql/app_db?sslmode=require")
                .unwrap();
        assert_eq!(socket_tls.ssl_mode, Some(SslMode::Require));
        assert_eq!(
            socket_tls.config.host.as_deref(),
            Some("/var/run/postgresql")
        );

        let dashed = parse_url_to_config("postgres://db%2Dprimary.internal:5432/app_db").unwrap();
        assert_eq!(dashed.config.host.as_deref(), Some("db-primary.internal"));

        assert!(matches!(
            parse_url_to_config("postgres://bad%ZZhost/app_db"),
            Err(Error::UrlParse(_))
        ));
    }

    #[test]
    fn test_parse_url_rejects_query_parameter_without_equals() {
        // libpq rejects these; treating them as empty values would silently clear credentials
        for bare in ["user", "password", "sslmode", "application_name"] {
            let url = format!("postgres://alice:secret@localhost:5432/app_db?{bare}");
            let err = parse_url_to_config(&url).expect_err("parameter without '=' must fail");
            let msg = err.to_string();
            assert!(
                matches!(err, Error::UrlParse(_)) && msg.contains("missing '='"),
                "expected missing '=' UrlParse for {bare}, got: {msg}"
            );
            assert!(!msg.contains("secret"), "must not leak the password: {msg}");
        }

        // Empty segments (`&&`, trailing `&`) are still skipped
        let parsed = parse_url_to_config(
            "postgres://u:p@localhost:5432/db?sslmode=disable&&application_name=app&",
        )
        .unwrap();
        assert_eq!(parsed.config.application_name.as_deref(), Some("app"));
    }

    #[test]
    fn test_parse_url_fallback_application_name_is_order_independent() {
        for (query, expected) in [
            ("fallback_application_name=fb&application_name=", Some("fb")),
            ("application_name=&fallback_application_name=fb", Some("fb")),
            (
                "fallback_application_name=fb&application_name=app",
                Some("app"),
            ),
            (
                "application_name=app&fallback_application_name=fb",
                Some("app"),
            ),
            (
                "fallback_application_name=fb&fallback_application_name=",
                None,
            ),
            ("application_name=app&application_name=", None),
        ] {
            let parsed =
                parse_url_to_config(&format!("postgres://u:p@localhost:5432/db?{query}")).unwrap();
            assert_eq!(
                parsed.config.application_name.as_deref(),
                expected,
                "query: {query}"
            );
        }
    }

    #[test]
    fn test_parse_url_ipv6_literal_host_strips_brackets() {
        let parsed = parse_url_to_config("postgres://alice:secret@[::1]:5432/app_db").unwrap();
        assert_eq!(parsed.config.host.as_deref(), Some("::1"));
        assert_eq!(parsed.config.port, Some(5432));

        let pg_cfg = build_pg_config_with_extras(&parsed.config, &parsed.pg_extras).unwrap();
        assert_eq!(
            pg_cfg.get_hosts(),
            &[tokio_postgres::config::Host::Tcp("::1".to_string())]
        );

        let full_v6 =
            parse_url_to_config("postgresql://alice:secret@[2001:db8::1]:5433/app_db").unwrap();
        assert_eq!(full_v6.config.host.as_deref(), Some("2001:db8::1"));
        assert_eq!(full_v6.config.port, Some(5433));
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

        for sys_val in ["system", "SYSTEM"] {
            let sys_url = format!(
                "postgres://alice:secret@localhost:5432/app_db?sslmode=verify-full&sslrootcert={sys_val}"
            );
            let parsed = parse_url_to_config(&sys_url)
                .expect("sslrootcert=system must parse cleanly and map to bundled webpki-roots");
            assert_eq!(parsed.ssl_mode, Some(SslMode::VerifyFull));
            assert_eq!(parsed.ssl_root_cert, Some(SslRootCert::System));
        }

        // sslnegotiation accepts postgres and direct (case-insensitive) with required-TLS modes;
        // rejects unknown values and rejects `direct` paired with weak/omitted sslmode.
        for neg in ["postgres", "direct", "DIRECT"] {
            let url = format!(
                "postgres://alice:secret@localhost:5432/app_db?sslmode=verify-full&sslnegotiation={neg}"
            );
            assert!(parse_url_to_config(&url).is_ok());
        }
        // sslrootcert=system upgrades omitted sslmode to verify-full, so direct is valid there too
        let sys_direct = parse_url_to_config(
            "postgres://alice:secret@localhost:5432/app_db?sslrootcert=system&sslnegotiation=direct",
        )
        .unwrap();
        assert_eq!(
            sys_direct.config.ssl_mode,
            Some(deadpool_postgres::SslMode::Require)
        );
        assert!(matches!(
            parse_url_to_config(
                "postgres://alice:secret@localhost:5432/app_db?sslnegotiation=bogus"
            ),
            Err(Error::UrlParse(_))
        ));
        for weak_direct in [
            "postgres://alice:secret@localhost:5432/app_db?sslnegotiation=direct",
            "postgres://alice:secret@localhost:5432/app_db?sslmode=disable&sslnegotiation=direct",
            "postgres://alice:secret@localhost:5432/app_db?sslmode=prefer&sslnegotiation=direct",
        ] {
            let err = parse_url_to_config(weak_direct)
                .expect_err("sslnegotiation=direct must reject weak/omitted sslmode");
            assert!(matches!(err, Error::UrlParse(_)));
        }

        // channel_binding maps disable/prefer/require and propagates into tokio_postgres::Config
        for (val, expected, expected_pg) in [
            (
                "disable",
                deadpool_postgres::ChannelBinding::Disable,
                tokio_postgres::config::ChannelBinding::Disable,
            ),
            (
                "prefer",
                deadpool_postgres::ChannelBinding::Prefer,
                tokio_postgres::config::ChannelBinding::Prefer,
            ),
            (
                "require",
                deadpool_postgres::ChannelBinding::Require,
                tokio_postgres::config::ChannelBinding::Require,
            ),
            (
                "REQUIRE",
                deadpool_postgres::ChannelBinding::Require,
                tokio_postgres::config::ChannelBinding::Require,
            ),
        ] {
            let url = format!(
                "postgres://alice:secret@localhost:5432/app_db?sslmode=require&channel_binding={val}"
            );
            let parsed = parse_url_to_config(&url).unwrap();
            assert_eq!(parsed.config.channel_binding, Some(expected));
            let pg_cfg = build_pg_config_with_extras(&parsed.config, &parsed.pg_extras).unwrap();
            assert_eq!(pg_cfg.get_channel_binding(), expected_pg);
        }
        assert!(matches!(
            parse_url_to_config(
                "postgres://alice:secret@localhost:5432/app_db?channel_binding=bogus"
            ),
            Err(Error::UrlParse(_))
        ));

        // Hosted PostgreSQL official URI formats parse cleanly:
        // 1) verify-full + sslrootcert=system + sslnegotiation=direct
        let ps_like = parse_url_to_config(
            "postgresql://user:pass@db.region.example.com:5432/postgres\
             ?sslmode=verify-full&sslrootcert=system&sslnegotiation=direct",
        )
        .unwrap();
        assert_eq!(
            ps_like.config.host.as_deref(),
            Some("db.region.example.com")
        );
        assert_eq!(ps_like.config.port, Some(5432));
        assert_eq!(ps_like.config.dbname.as_deref(), Some("postgres"));
        assert_eq!(ps_like.ssl_mode, Some(SslMode::VerifyFull));
        assert_eq!(ps_like.ssl_root_cert, Some(SslRootCert::System));

        // 2) require + channel_binding=require
        let channel_binding_uri = parse_url_to_config(
            "postgresql://user:pass@ep-cool-host.us-east-2.example.com/appdb\
             ?sslmode=require&channel_binding=require",
        )
        .unwrap();
        assert_eq!(
            channel_binding_uri.config.host.as_deref(),
            Some("ep-cool-host.us-east-2.example.com")
        );
        assert_eq!(channel_binding_uri.config.dbname.as_deref(), Some("appdb"));
        assert_eq!(channel_binding_uri.ssl_mode, Some(SslMode::Require));
        assert_eq!(
            channel_binding_uri.config.channel_binding,
            Some(deadpool_postgres::ChannelBinding::Require)
        );

        for param in [
            "sslcert=/tmp/c.pem",
            "sslkey=/tmp/k.pem",
            "sslpassword=pw",
            "sslcrl=/tmp/crl.pem",
            "sslcrldir=/tmp/crls",
            "host=/var/run/postgresql",
        ] {
            let url = format!("postgres://alice:secret@localhost:5432/app_db?{param}");
            let unsupported = parse_url_to_config(&url)
                .expect_err("expected UrlParse error for unsupported libpq URL parameter");
            assert!(matches!(unsupported, Error::UrlParse(_)));
            let msg = unsupported.to_string();
            assert!(
                msg.contains("from_config_with_tls"),
                "error should direct caller to from_config_with_tls, got: {msg}"
            );
            assert!(
                !msg.contains("via `from_url_with_tls`"),
                "error must not suggest from_url_with_tls for parameters rejected there: {msg}"
            );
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
    fn test_from_url_sslrootcert_and_verify_ca_rules() {
        // PEM sslrootcert without sslmode returns Error::Tls
        let err =
            PooledConnection::from_url("postgres://u:p@localhost:5432/db?sslrootcert=/tmp/ca.pem")
                .expect_err("PEM sslrootcert without sslmode must fail");
        assert!(matches!(err, Error::Tls(_)));

        // sslrootcert=system with any weak sslmode returns Error::UrlParse (matching libpq)
        for weak in ["disable", "prefer", "require", "verify-ca"] {
            let url = format!("postgres://u:p@localhost:5432/db?sslmode={weak}&sslrootcert=system");
            let err = PooledConnection::from_url(&url)
                .expect_err("sslrootcert=system must reject weak sslmode");
            assert!(
                matches!(err, Error::UrlParse(_)),
                "expected UrlParse for sslmode={weak}&sslrootcert=system, got {err:?}"
            );
            assert!(err.to_string().contains("verify-full"));
        }

        // sslmode=verify-ca without explicit PEM sslrootcert returns Error::UrlParse
        let verify_ca_no_cert =
            PooledConnection::from_url("postgres://u:p@localhost:5432/db?sslmode=verify-ca")
                .expect_err("sslmode=verify-ca without sslrootcert must fail with UrlParse");
        assert!(matches!(verify_ca_no_cert, Error::UrlParse(_)));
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

    #[cfg(not(any(feature = "tls-rustls", feature = "tls-rustls-ring")))]
    #[test]
    fn test_from_url_tls_modes_fail_without_tls_feature() {
        for url in [
            "postgres://u:p@localhost:5432/db?sslmode=require",
            "postgres://u:p@localhost:5432/db?sslmode=verify-ca&sslrootcert=/tmp/ca.pem",
            "postgres://u:p@localhost:5432/db?sslmode=verify-full",
            "postgres://u:p@localhost:5432/db?sslrootcert=system",
        ] {
            let err = PooledConnection::from_url(url)
                .expect_err("expected TLS error when tls-rustls feature is disabled");
            assert!(
                matches!(err, Error::Tls(_)),
                "expected Error::Tls for {url}, got {err:?}"
            );
        }

        let mut cfg = Config::new();
        cfg.host = Some("localhost".to_string());
        cfg.dbname = Some("db".to_string());
        cfg.ssl_mode = Some(deadpool_postgres::SslMode::Require);
        let err_cfg = PooledConnection::from_config(cfg)
            .expect_err("expected TLS error for Config with SslMode::Require without tls-rustls");
        assert!(matches!(err_cfg, Error::Tls(_)));
    }

    #[cfg(any(feature = "tls-rustls", feature = "tls-rustls-ring"))]
    #[test]
    fn test_default_rustls_provider_selection() {
        // Tell the providers apart through public API rather than Debug output: aws-lc-rs offers
        // the X25519MLKEM768 hybrid key exchange by default, ring does not implement ML-KEM.
        fn kx_group_names(provider: &rustls::crypto::CryptoProvider) -> Vec<rustls::NamedGroup> {
            provider
                .kx_groups
                .iter()
                .map(|group| rustls::crypto::SupportedKxGroup::name(*group))
                .collect()
        }

        let selected = kx_group_names(&default_rustls_provider());

        #[cfg(feature = "tls-rustls")]
        {
            let expected = kx_group_names(&rustls::crypto::aws_lc_rs::default_provider());
            assert_eq!(selected, expected);
            assert!(selected.contains(&rustls::NamedGroup::X25519MLKEM768));
        }

        #[cfg(all(feature = "tls-rustls-ring", not(feature = "tls-rustls")))]
        {
            #[allow(deprecated)]
            let expected = kx_group_names(&rustls::crypto::ring::default_provider());
            assert_eq!(selected, expected);
            assert!(!selected.contains(&rustls::NamedGroup::X25519MLKEM768));
        }

        // Building connectors must succeed explicitly via builder_with_provider without
        // requiring a process-wide CryptoProvider::install_default (even when both features
        // are enabled simultaneously).
        assert!(build_rustls_no_verify_connector().is_ok());
        assert!(build_rustls_verify_full_connector(None).is_ok());
    }

    #[cfg(any(feature = "tls-rustls", feature = "tls-rustls-ring"))]
    #[test]
    fn test_from_url_tls_modes_and_sslrootcert_errors_with_tls_feature() {
        for mode in ["require", "verify-full"] {
            let url = format!("postgres://u:p@localhost:5432/db?sslmode={mode}");
            assert!(
                PooledConnection::from_url(&url).is_ok(),
                "sslmode={mode} should construct pool with tls-rustls enabled"
            );
        }

        // sslrootcert=system alone defaults to verify-full and constructs pool cleanly
        assert!(
            PooledConnection::from_url("postgres://u:p@localhost:5432/db?sslrootcert=system")
                .is_ok()
        );

        // Missing sslrootcert file fails at pool creation time for require/verify-ca/verify-full
        for mode in ["require", "verify-ca", "verify-full"] {
            let url = format!(
                "postgres://u:p@localhost:5432/db?sslmode={mode}&sslrootcert=/nonexistent/conservator-ca.pem"
            );
            let err = PooledConnection::from_url(&url)
                .expect_err("missing sslrootcert file must fail with Error::Tls");
            assert!(matches!(err, Error::Tls(_)));
        }

        // Hosted PostgreSQL URI combinations build pools cleanly when tls-rustls is enabled
        assert!(
            PooledConnection::from_url(
                "postgresql://user:pass@db.region.example.com:5432/postgres\
                 ?sslmode=verify-full&sslrootcert=system&sslnegotiation=direct"
            )
            .is_ok()
        );
        assert!(
            PooledConnection::from_url(
                "postgresql://user:pass@ep-cool-host.us-east-2.example.com/appdb\
                 ?sslmode=require&channel_binding=require"
            )
            .is_ok()
        );

        let mut cfg = Config::new();
        cfg.host = Some("localhost".to_string());
        cfg.dbname = Some("db".to_string());
        cfg.ssl_mode = Some(deadpool_postgres::SslMode::Require);
        assert!(PooledConnection::from_config(cfg).is_ok());
    }

    #[test]
    fn test_statement_cache_defaults_and_toggles() {
        let pool = PooledConnection::from_url("postgres://u:p@localhost:5432/db").unwrap();
        assert!(pool.statement_cache_enabled());
        assert_eq!(
            pool.statement_cache_capacity(),
            DEFAULT_STATEMENT_CACHE_CAPACITY
        );

        let mut pool = pool
            .with_statement_cache(false)
            .with_statement_cache_capacity(64);
        assert!(!pool.statement_cache_enabled());
        assert_eq!(pool.statement_cache_capacity(), 64);

        pool.set_statement_cache(true);
        pool.set_statement_cache_capacity(128);
        assert!(pool.statement_cache_enabled());
        assert_eq!(pool.statement_cache_capacity(), 128);
    }

    #[test]
    fn test_from_url_pool_defaults_unchanged() {
        let url = "postgres://u:p@localhost:5432/db";
        let pool = PooledConnection::from_url(url).unwrap();
        assert_eq!(pool.max_size(), PoolConfig::default().max_size);
        assert_eq!(pool.recycling_method(), Some(&RecyclingMethod::Fast));
        assert_eq!(
            pool.manager_config().map(|config| &config.recycling_method),
            Some(&RecyclingMethod::Fast)
        );
        let timeouts = pool.timeouts();
        assert_eq!(timeouts.wait, None);
        assert_eq!(timeouts.create, None);
        assert_eq!(timeouts.recycle, None);

        // Passing the default configs explicitly builds the same pool as `from_url`
        let explicit = PooledConnection::from_url_with_pool_config(
            url,
            PoolConfig::default(),
            ManagerConfig::default(),
        )
        .unwrap();
        assert_eq!(explicit.max_size(), pool.max_size());
        assert_eq!(explicit.recycling_method(), Some(&RecyclingMethod::Fast));
        let timeouts = explicit.timeouts();
        assert_eq!(timeouts.wait, None);
        assert_eq!(timeouts.create, None);
        assert_eq!(timeouts.recycle, None);
        assert!(explicit.statement_cache_enabled());
        assert_eq!(
            explicit.statement_cache_capacity(),
            DEFAULT_STATEMENT_CACHE_CAPACITY
        );
    }

    #[test]
    fn test_from_url_with_pool_config_applies_and_reads_back() {
        let pool_config = PoolConfig {
            max_size: 3,
            timeouts: Timeouts {
                wait: Some(Duration::from_millis(250)),
                create: Some(Duration::from_secs(2)),
                recycle: Some(Duration::from_secs(1)),
            },
            queue_mode: deadpool_postgres::QueueMode::Lifo,
        };
        for method in [
            RecyclingMethod::Fast,
            RecyclingMethod::Verified,
            RecyclingMethod::Clean,
            RecyclingMethod::Custom("SELECT 1".to_string()),
        ] {
            let pool = PooledConnection::from_url_with_pool_config(
                "postgres://u:p@localhost:5432/db?sslmode=disable&application_name=app&keepalives_idle=30",
                pool_config,
                ManagerConfig {
                    recycling_method: method.clone(),
                },
            )
            .unwrap();
            assert_eq!(pool.max_size(), 3);
            assert_eq!(pool.pool().status().max_size, 3);
            let timeouts = pool.timeouts();
            assert_eq!(timeouts.wait, Some(Duration::from_millis(250)));
            assert_eq!(timeouts.create, Some(Duration::from_secs(2)));
            assert_eq!(timeouts.recycle, Some(Duration::from_secs(1)));
            assert_eq!(pool.recycling_method(), Some(&method));

            let cloned = pool.clone();
            assert_eq!(cloned.recycling_method(), Some(&method));
            assert_eq!(cloned.max_size(), 3);
        }
    }

    #[test]
    fn test_from_url_with_pool_config_validates_url_like_from_url() {
        for url in [
            "not a url",
            "postgres://u:p@localhost:5432/db?unknown_key=1",
            "postgres://u:p@localhost:5432/db?SSLMODE=disable",
            "postgres://u:p@localhost:5432/db?sslmode=bogus",
        ] {
            let err = PooledConnection::from_url_with_pool_config(
                url,
                PoolConfig::new(2),
                ManagerConfig::default(),
            )
            .expect_err("invalid URL must be rejected");
            assert!(
                matches!(err, Error::UrlParse(_)),
                "expected Error::UrlParse for {url}, got {err:?}"
            );
            assert!(matches!(
                PooledConnection::from_url(url),
                Err(Error::UrlParse(_))
            ));
        }
    }

    #[test]
    fn test_from_url_with_pool_config_rejects_zero_max_size() {
        for manager_config in [
            ManagerConfig::default(),
            ManagerConfig {
                recycling_method: RecyclingMethod::Verified,
            },
        ] {
            let err = PooledConnection::from_url_with_pool_config(
                "postgres://u:p@localhost:5432/db",
                PoolConfig::new(0),
                manager_config,
            )
            .expect_err("max_size = 0 must be rejected");
            assert!(
                matches!(&err, Error::InvalidPoolConfig(msg) if msg.contains("max_size")),
                "expected Error::InvalidPoolConfig, got {err:?}"
            );
        }

        // Also with timeouts set: the pool would never hand out a connection either way
        let mut pool_config = PoolConfig::new(0);
        pool_config.timeouts.wait = Some(Duration::from_millis(10));
        assert!(matches!(
            PooledConnection::from_url_with_pool_config(
                "postgres://u:p@localhost:5432/db",
                pool_config,
                ManagerConfig::default(),
            ),
            Err(Error::InvalidPoolConfig(_))
        ));

        // The smallest valid pool is accepted
        let pool = PooledConnection::from_url_with_pool_config(
            "postgres://u:p@localhost:5432/db",
            PoolConfig::new(1),
            ManagerConfig::default(),
        )
        .unwrap();
        assert_eq!(pool.max_size(), 1);
    }

    #[cfg(not(any(feature = "tls-rustls", feature = "tls-rustls-ring")))]
    #[test]
    fn test_from_url_with_pool_config_tls_modes_fail_without_tls_feature() {
        let err = PooledConnection::from_url_with_pool_config(
            "postgres://u:p@localhost:5432/db?sslmode=require",
            PoolConfig::new(2),
            ManagerConfig::default(),
        )
        .expect_err("expected TLS error when no TLS feature is enabled");
        assert!(matches!(err, Error::Tls(_)), "got {err:?}");
    }

    #[cfg(any(feature = "tls-rustls", feature = "tls-rustls-ring"))]
    #[test]
    fn test_from_url_with_pool_config_selects_tls_like_from_url() {
        let pool = PooledConnection::from_url_with_pool_config(
            "postgres://u:p@localhost:5432/db?sslmode=verify-full",
            PoolConfig::new(4),
            ManagerConfig {
                recycling_method: RecyclingMethod::Verified,
            },
        )
        .unwrap();
        assert_eq!(pool.max_size(), 4);
        assert_eq!(pool.recycling_method(), Some(&RecyclingMethod::Verified));
    }

    #[test]
    fn test_pool_settings_read_back_from_config_and_from_pool() {
        let mut cfg = Config::new();
        cfg.host = Some("localhost".to_string());
        cfg.dbname = Some("db".to_string());
        cfg.pool = Some(PoolConfig::new(5));
        cfg.manager = Some(ManagerConfig {
            recycling_method: RecyclingMethod::Verified,
        });
        let pool = PooledConnection::from_config(cfg).unwrap();
        assert_eq!(pool.max_size(), 5);
        assert_eq!(pool.recycling_method(), Some(&RecyclingMethod::Verified));

        // `from_config` without `config.manager` keeps the `Fast` default
        let mut cfg = Config::new();
        cfg.host = Some("localhost".to_string());
        cfg.dbname = Some("db".to_string());
        let default_pool = PooledConnection::from_config(cfg).unwrap();
        assert_eq!(
            default_pool.recycling_method(),
            Some(&RecyclingMethod::Fast)
        );
        assert_eq!(default_pool.max_size(), PoolConfig::default().max_size);

        // A wrapped pool has no known manager config, but max_size and timeouts still read back
        let wrapped = PooledConnection::from(pool.pool().clone());
        assert_eq!(wrapped.max_size(), 5);
        assert_eq!(wrapped.timeouts().wait, None);
        assert!(wrapped.manager_config().is_none());
        assert!(wrapped.recycling_method().is_none());

        // max_size reads the live pool, so a resize is visible from every clone
        let cloned = pool.clone();
        pool.pool().resize(2);
        assert_eq!(cloned.max_size(), 2);
        assert_eq!(wrapped.max_size(), 2);
    }

    #[test]
    fn test_lru_key_set_evicts_least_recently_used_and_respects_touch() {
        let mut lru = LruKeySet::default();
        lru.touch("q1");
        lru.touch("q2");
        lru.touch("q3");
        assert!(lru.evict_to_capacity(3).is_empty());

        // Touch q1 so q2 becomes the least-recently-used entry (reuses existing Arc<str>)
        lru.touch("q1");
        lru.touch("q4");
        let evicted: Vec<String> = lru
            .evict_to_capacity(3)
            .into_iter()
            .map(|k| k.to_string())
            .collect();
        assert_eq!(evicted, vec!["q2".to_string()]);
        assert_eq!(lru.len(), 3);

        // Shrinking capacity evicts remaining oldest entries in LRU order (q3, then q1)
        let shrunk: Vec<String> = lru
            .evict_to_capacity(1)
            .into_iter()
            .map(|k| k.to_string())
            .collect();
        assert_eq!(shrunk, vec!["q3".to_string(), "q1".to_string()]);
        assert_eq!(lru.len(), 1);

        // Explicit remove and clear
        lru.remove("q4");
        assert_eq!(lru.len(), 0);

        lru.touch("q5");
        lru.clear();
        assert_eq!(lru.len(), 0);
    }

    #[test]
    fn test_cached_plan_changed_detection_is_locale_independent() {
        use tokio_postgres::error::SqlState;

        // Matches RevalidateCachedQuery regardless of localized lc_messages text
        assert!(matches_cached_plan_changed(
            &SqlState::FEATURE_NOT_SUPPORTED,
            Some("RevalidateCachedQuery"),
            "缓存的计划不能更改结果类型",
        ));
        assert!(matches_cached_plan_changed(
            &SqlState::FEATURE_NOT_SUPPORTED,
            Some("RevalidateCachedQuery"),
            "zwischengespeicherter Plan darf Ergebnistyp nicht ändern",
        ));

        // Rejects other 0A000 routines (e.g. FOR UPDATE + DISTINCT)
        assert!(!matches_cached_plan_changed(
            &SqlState::FEATURE_NOT_SUPPORTED,
            Some("transformLockingClause"),
            "FOR UPDATE is not allowed with DISTINCT clause",
        ));

        // Falls back to English message only when routine is absent (e.g. stripped by a proxy)
        assert!(matches_cached_plan_changed(
            &SqlState::FEATURE_NOT_SUPPORTED,
            None,
            "cached plan must not change result type",
        ));
        assert!(!matches_cached_plan_changed(
            &SqlState::FEATURE_NOT_SUPPORTED,
            None,
            "some other unsupported feature",
        ));

        // Never matches non-0A000 SQLSTATEs
        assert!(!matches_cached_plan_changed(
            &SqlState::IN_FAILED_SQL_TRANSACTION,
            Some("RevalidateCachedQuery"),
            "cached plan must not change result type",
        ));
    }

    #[test]
    fn test_lru_registry_assigns_unique_monotonic_ids_and_prevents_address_reuse_aliasing() {
        let registry: StatementCacheLruRegistry<usize> = StatementCacheLruRegistry::new();

        let conn_a = Arc::new(1usize);
        let lru_a1 = registry.get_or_register(&conn_a);
        let lru_a2 = registry.get_or_register(&conn_a);
        assert_eq!(lru_a1.id, lru_a2.id);
        assert!(Arc::ptr_eq(&lru_a1, &lru_a2));

        // Populate state on conn_a, then drop conn_a so its heap address may be reused
        {
            let mut keys = lru_a1.keys.lock().unwrap();
            keys.touch("SELECT 1");
            assert_eq!(keys.len(), 1);
        }
        let id_a = lru_a1.id;
        drop(conn_a);
        drop(lru_a1);
        drop(lru_a2);

        // New connections always get strictly increasing unique IDs and clean LRU state
        let mut last_id = id_a;
        for i in 2..=10usize {
            let conn_new = Arc::new(i);
            let lru_new = registry.get_or_register(&conn_new);
            assert!(
                lru_new.id > last_id,
                "expected monotonic ID > {last_id}, got {}",
                lru_new.id
            );
            last_id = lru_new.id;
            assert!(lru_new.keys.lock().unwrap().is_empty());

            // Registry clear empties keys even on an already checked-out ConnectionLru handle
            lru_new.keys.lock().unwrap().touch("SELECT 2");
            assert_eq!(lru_new.keys.lock().unwrap().len(), 1);
            registry.clear();
            assert!(lru_new.keys.lock().unwrap().is_empty());
        }
    }
}
