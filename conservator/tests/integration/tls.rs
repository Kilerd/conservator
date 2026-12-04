//! Integration tests for URL sslmode parsing and TLS connections against real PostgreSQL.

use conservator::{Executor, PooledConnection};
use std::sync::OnceLock;
use testcontainers::{Container, clients::Cli};
use testcontainers_modules::postgres::Postgres;
use tokio_postgres::NoTls;

static DOCKER: OnceLock<Cli> = OnceLock::new();
static PLAIN_CONTAINER: OnceLock<Container<'static, Postgres>> = OnceLock::new();

fn docker() -> &'static Cli {
    DOCKER.get_or_init(Cli::default)
}

fn plain_postgres() -> &'static Container<'static, Postgres> {
    PLAIN_CONTAINER.get_or_init(|| docker().run(Postgres::default()))
}

#[tokio::test]
async fn test_from_url_sslmode_disable_prefer_and_query_params() {
    let port = plain_postgres().get_host_port_ipv4(5432);

    // Default (omitted sslmode), sslmode=disable, and sslmode=prefer all connect to non-TLS Postgres
    for suffix in ["", "?sslmode=disable", "?sslmode=prefer"] {
        let url = format!("postgres://postgres:postgres@127.0.0.1:{port}/postgres{suffix}");
        let pool = PooledConnection::from_url(&url).unwrap();
        let val: i32 = pool.query_scalar("SELECT 1", &[]).await.unwrap();
        assert_eq!(val, 1);
        let ssl_active: bool = pool
            .query_scalar(
                "SELECT ssl FROM pg_stat_ssl WHERE pid = pg_backend_pid()",
                &[],
            )
            .await
            .unwrap();
        assert!(
            !ssl_active,
            "plaintext server must report ssl=false for suffix '{suffix}'"
        );
    }

    // connect_timeout=0 disables timeout (matching libpq) rather than timing out immediately
    let url_zero_timeout =
        format!("postgres://postgres:postgres@127.0.0.1:{port}/postgres?connect_timeout=0");
    let pool_zero_timeout = PooledConnection::from_url(&url_zero_timeout).unwrap();
    let val_zero: i32 = pool_zero_timeout
        .query_scalar("SELECT 42", &[])
        .await
        .unwrap();
    assert_eq!(val_zero, 42);

    // application_name and connect_timeout parsed from URL query string
    let url = format!(
        "postgres://postgres:postgres@127.0.0.1:{port}/postgres\
         ?sslmode=disable&application_name=conservator_tls_it&connect_timeout=5"
    );
    let pool = PooledConnection::from_url(&url).unwrap();
    let app_name: String = pool
        .query_scalar("SHOW application_name", &[])
        .await
        .unwrap();
    assert_eq!(app_name, "conservator_tls_it");

    // from_url_with_tls works with explicit NoTls
    let pool_explicit = PooledConnection::from_url_with_tls(
        &format!("postgres://postgres:postgres@127.0.0.1:{port}/postgres?sslmode=disable"),
        NoTls,
    )
    .unwrap();
    let val: i32 = pool_explicit.query_scalar("SELECT 2", &[]).await.unwrap();
    assert_eq!(val, 2);

    // PooledConnection is Clone and safe to share across tasks; Debug never leaks credentials
    let cloned = pool_explicit.clone();
    let pool_dbg = format!("{:?}", cloned);
    assert!(pool_dbg.contains("PooledConnection"));
    assert!(!pool_dbg.contains("postgres:postgres"));

    let mut conn = cloned.get().await.unwrap();
    let conn_dbg = format!("{:?}", conn);
    assert!(conn_dbg.contains("Connection"));
    assert!(!conn_dbg.contains("postgres"));

    let tx = conn.begin().await.unwrap();
    let tx_dbg = format!("{:?}", tx);
    assert!(tx_dbg.contains("Transaction"));
    let val_tx: i32 = tx.query_scalar("SELECT 3", &[]).await.unwrap();
    assert_eq!(val_tx, 3);
    tx.commit().await.unwrap();
}

#[tokio::test]
async fn test_from_url_percent_decoded_credentials_and_dbname() {
    let port = plain_postgres().get_host_port_ipv4(5432);
    let admin = PooledConnection::from_url(&format!(
        "postgres://postgres:postgres@127.0.0.1:{port}/postgres?sslmode=disable"
    ))
    .unwrap();

    // Create a role whose username contains `@` and password contains `@`, `%`, `:`, `/`, `+`,
    // and a database whose name contains a space, then connect using percent-encoded URI syntax.
    {
        let conn = admin.get().await.unwrap();
        conn.client()
            .batch_execute(
                r#"
                DO $$
                BEGIN
                    IF NOT EXISTS (SELECT 1 FROM pg_roles WHERE rolname = 'user@percent') THEN
                        CREATE ROLE "user@percent" LOGIN PASSWORD 'p@ss%w0rd:1/2+3';
                    END IF;
                END
                $$;
                "#,
            )
            .await
            .unwrap();
        let db_exists: bool = conn
            .query_scalar(
                "SELECT EXISTS(SELECT 1 FROM pg_database WHERE datname = 'my db-1')",
                &[],
            )
            .await
            .unwrap();
        if !db_exists {
            conn.client()
                .batch_execute(r#"CREATE DATABASE "my db-1" OWNER "user@percent""#)
                .await
                .unwrap();
        }
    }

    // Confirm PostgreSQL rejects an incorrect/un-decoded password for this role with SQLSTATE 28P01
    let wrong_pw_pool = PooledConnection::from_url(&format!(
        "postgres://user%40percent:wrong_password@127.0.0.1:{port}/my%20db-1?sslmode=disable"
    ))
    .unwrap();
    let wrong_pw_err = wrong_pw_pool
        .get()
        .await
        .expect_err("PostgreSQL must enforce password authentication for the test role");
    assert_eq!(
        wrong_pw_err.sql_state(),
        Some(&conservator::SqlState::INVALID_PASSWORD),
        "expected PostgreSQL SQLSTATE 28P01 (invalid_password), got: {wrong_pw_err}"
    );

    // Connect with percent-encoded username, password (`@`, `%`, `:`, `/`, `+`), and dbname (`%20`)
    let decoded_pool = PooledConnection::from_url(&format!(
        "postgres://user%40percent:p%40ss%25w0rd%3A1%2F2+3@127.0.0.1:{port}/my%20db-1?sslmode=disable"
    ))
    .unwrap();
    let current_user: String = decoded_pool
        .query_scalar("SELECT current_user::text", &[])
        .await
        .unwrap();
    let current_db: String = decoded_pool
        .query_scalar("SELECT current_database()::text", &[])
        .await
        .unwrap();
    assert_eq!(current_user, "user@percent");
    assert_eq!(current_db, "my db-1");
}

#[tokio::test]
async fn test_from_url_options_fallback_application_name_and_hostaddr_reach_server() {
    let port = plain_postgres().get_host_port_ipv4(5432);

    // `options` is sent as startup options, and `fallback_application_name` is used when
    // `application_name` is absent.
    let pool = PooledConnection::from_url(&format!(
        "postgres://postgres:postgres@127.0.0.1:{port}/postgres\
         ?options=-c%20search_path%3Dconservator_options_it\
         &fallback_application_name=conservator_fallback_it"
    ))
    .unwrap();
    let search_path: String = pool.query_scalar("SHOW search_path", &[]).await.unwrap();
    assert_eq!(search_path, "conservator_options_it");
    let app_name: String = pool
        .query_scalar("SHOW application_name", &[])
        .await
        .unwrap();
    assert_eq!(app_name, "conservator_fallback_it");

    // `hostaddr` without a host in the authority connects to that address
    let pool = PooledConnection::from_url(&format!(
        "postgres:///postgres?hostaddr=127.0.0.1&port={port}\
         &user=postgres&password=postgres&sslmode=disable"
    ))
    .unwrap();
    let val: i32 = pool.query_scalar("SELECT 1", &[]).await.unwrap();
    assert_eq!(val, 1);
}

#[cfg(any(feature = "tls-rustls", feature = "tls-rustls-ring"))]
mod rustls_tests {
    use super::*;
    use conservator::{Error, MakeRustlsConnect};
    use deadpool_postgres::Config;
    use std::path::PathBuf;
    use std::process::Command;
    use std::sync::Arc;
    use testcontainers::RunnableImage;

    struct TlsPostgresFixture {
        container: Container<'static, Postgres>,
        cert_der: Vec<u8>,
        ca_pem_path: PathBuf,
        other_ca_pem_path: PathBuf,
    }

    static TLS_FIXTURE: OnceLock<TlsPostgresFixture> = OnceLock::new();

    fn format_error_chain(err: &dyn std::error::Error) -> String {
        let mut parts = vec![err.to_string()];
        let mut current = err.source();
        while let Some(src) = current {
            parts.push(src.to_string());
            current = src.source();
        }
        parts.join(" | ")
    }

    fn assert_tls_failure(err: &conservator::Error, context: &str) {
        let chain = format_error_chain(err);
        let lower = chain.to_ascii_lowercase();
        assert!(
            !lower.contains("timed out") && !lower.contains("timeout"),
            "{context}: expected TLS error, got timeout: {chain}"
        );
        assert!(
            lower.contains("tls")
                || lower.contains("ssl")
                || lower.contains("certificate")
                || lower.contains("invalid")
                || lower.contains("unknown")
                || lower.contains("not valid for name")
                || lower.contains("error performing"),
            "{context}: expected TLS/certificate error, got: {chain}"
        );
    }

    fn tls_postgres() -> &'static TlsPostgresFixture {
        TLS_FIXTURE.get_or_init(|| {
            let base_dir: PathBuf =
                std::env::temp_dir().join(format!("conservator_tls_it_{}", uuid::Uuid::new_v4()));
            let certs_dir = base_dir.join("certs");
            let init_dir = base_dir.join("init");
            std::fs::create_dir_all(&certs_dir).unwrap();
            std::fs::create_dir_all(&init_dir).unwrap();

            let ca_key_path = certs_dir.join("ca.key");
            let ca_crt_path = certs_dir.join("ca.crt");
            let ca_der_path = certs_dir.join("ca.der");
            let other_ca_key_path = certs_dir.join("other_ca.key");
            let other_ca_crt_path = certs_dir.join("other_ca.crt");
            let key_path = certs_dir.join("server.key");
            let csr_path = certs_dir.join("server.csr");
            let ext_path = certs_dir.join("server.ext");
            let crt_path = certs_dir.join("server.crt");

            let ca_status = Command::new("openssl")
                .args([
                    "req",
                    "-x509",
                    "-newkey",
                    "rsa:2048",
                    "-nodes",
                    "-keyout",
                    ca_key_path.to_str().unwrap(),
                    "-out",
                    ca_crt_path.to_str().unwrap(),
                    "-days",
                    "1",
                    "-subj",
                    "/CN=Conservator Test CA",
                    "-addext",
                    "basicConstraints=critical,CA:TRUE",
                    "-addext",
                    "keyUsage=critical,keyCertSign,cRLSign",
                ])
                .status()
                .expect("openssl must be installed to run TLS integration tests");
            assert!(ca_status.success(), "openssl CA req failed");

            // Generate a second unrelated CA to verify sslrootcert rejects untrusted chains
            let other_ca_status = Command::new("openssl")
                .args([
                    "req",
                    "-x509",
                    "-newkey",
                    "rsa:2048",
                    "-nodes",
                    "-keyout",
                    other_ca_key_path.to_str().unwrap(),
                    "-out",
                    other_ca_crt_path.to_str().unwrap(),
                    "-days",
                    "1",
                    "-subj",
                    "/CN=Conservator Untrusted Other CA",
                    "-addext",
                    "basicConstraints=critical,CA:TRUE",
                    "-addext",
                    "keyUsage=critical,keyCertSign,cRLSign",
                ])
                .status()
                .expect("openssl other CA req failed");
            assert!(other_ca_status.success(), "openssl other CA req failed");

            let der_status = Command::new("openssl")
                .args([
                    "x509",
                    "-in",
                    ca_crt_path.to_str().unwrap(),
                    "-outform",
                    "DER",
                    "-out",
                    ca_der_path.to_str().unwrap(),
                ])
                .status()
                .expect("openssl x509 conversion failed");
            assert!(der_status.success(), "openssl x509 DER conversion failed");

            let csr_status = Command::new("openssl")
                .args([
                    "req",
                    "-newkey",
                    "rsa:2048",
                    "-nodes",
                    "-keyout",
                    key_path.to_str().unwrap(),
                    "-out",
                    csr_path.to_str().unwrap(),
                    "-subj",
                    "/CN=localhost",
                ])
                .status()
                .expect("openssl server csr failed");
            assert!(csr_status.success(), "openssl server csr failed");

            // SAN intentionally contains ONLY DNS:localhost (not IP:127.0.0.1) so connecting
            // via 127.0.0.1 exercises hostname mismatch under verify-full vs verify-ca.
            std::fs::write(
                &ext_path,
                "basicConstraints=critical,CA:FALSE\n\
                 keyUsage=critical,digitalSignature,keyEncipherment\n\
                 extendedKeyUsage=serverAuth\n\
                 subjectAltName=DNS:localhost\n",
            )
            .unwrap();

            let sign_status = Command::new("openssl")
                .args([
                    "x509",
                    "-req",
                    "-in",
                    csr_path.to_str().unwrap(),
                    "-CA",
                    ca_crt_path.to_str().unwrap(),
                    "-CAkey",
                    ca_key_path.to_str().unwrap(),
                    "-CAcreateserial",
                    "-out",
                    crt_path.to_str().unwrap(),
                    "-days",
                    "1",
                    "-extfile",
                    ext_path.to_str().unwrap(),
                ])
                .status()
                .expect("openssl x509 sign failed");
            assert!(sign_status.success(), "openssl x509 sign failed");

            let cert_der = std::fs::read(&ca_der_path).unwrap();

            let init_script_path = init_dir.join("00-enable-ssl.sh");
            // Configure SSL + SCRAM-SHA-256 so TLS connections support SCRAM-SHA-256-PLUS
            // channel binding (`tls-server-end-point`), while plaintext connections still
            // authenticate via SCRAM-SHA-256 (and fail if `channel_binding=require`).
            let init_script = "#!/bin/sh\n\
set -e\n\
cp /tls-certs/server.crt \"$PGDATA/server.crt\"\n\
cp /tls-certs/server.key \"$PGDATA/server.key\"\n\
chmod 600 \"$PGDATA/server.key\"\n\
echo \"ssl = on\" >> \"$PGDATA/postgresql.conf\"\n\
echo \"ssl_cert_file = 'server.crt'\" >> \"$PGDATA/postgresql.conf\"\n\
echo \"ssl_key_file = 'server.key'\" >> \"$PGDATA/postgresql.conf\"\n\
echo \"password_encryption = 'scram-sha-256'\" >> \"$PGDATA/postgresql.conf\"\n\
PG_USER=\"${POSTGRES_USER:-postgres}\"\n\
PG_DB=\"${POSTGRES_DB:-postgres}\"\n\
psql -v ON_ERROR_STOP=1 --username \"$PG_USER\" --dbname \"$PG_DB\" <<SQL\n\
SET password_encryption = 'scram-sha-256';\n\
ALTER USER \"$PG_USER\" WITH PASSWORD 'postgres';\n\
SQL\n\
cat > \"$PGDATA/pg_hba.conf\" <<'HBA'\n\
local     all all     trust\n\
hostssl   all all all scram-sha-256\n\
hostnossl all all all scram-sha-256\n\
HBA\n";
            std::fs::write(&init_script_path, init_script).unwrap();

            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                std::fs::set_permissions(&base_dir, std::fs::Permissions::from_mode(0o755))
                    .unwrap();
                std::fs::set_permissions(&certs_dir, std::fs::Permissions::from_mode(0o755))
                    .unwrap();
                std::fs::set_permissions(&init_dir, std::fs::Permissions::from_mode(0o755))
                    .unwrap();
                std::fs::set_permissions(&key_path, std::fs::Permissions::from_mode(0o644))
                    .unwrap();
                std::fs::set_permissions(&crt_path, std::fs::Permissions::from_mode(0o644))
                    .unwrap();
                std::fs::set_permissions(&init_script_path, std::fs::Permissions::from_mode(0o755))
                    .unwrap();
            }

            let image = RunnableImage::from(Postgres::default())
                .with_volume((certs_dir.to_string_lossy().into_owned(), "/tls-certs"))
                .with_volume((
                    init_dir.to_string_lossy().into_owned(),
                    "/docker-entrypoint-initdb.d",
                ));

            let container = docker().run(image);

            TlsPostgresFixture {
                container,
                cert_der,
                ca_pem_path: ca_crt_path,
                other_ca_pem_path: other_ca_crt_path,
            }
        })
    }

    #[cfg(feature = "tls-rustls")]
    fn test_rustls_provider() -> Arc<rustls::crypto::CryptoProvider> {
        Arc::new(rustls::crypto::aws_lc_rs::default_provider())
    }

    #[cfg(all(feature = "tls-rustls-ring", not(feature = "tls-rustls")))]
    fn test_rustls_provider() -> Arc<rustls::crypto::CryptoProvider> {
        #[allow(deprecated)]
        Arc::new(rustls::crypto::ring::default_provider())
    }

    fn custom_rustls_connector(cert_der: &[u8]) -> MakeRustlsConnect {
        let mut root_store = rustls::RootCertStore::empty();
        root_store
            .add(rustls::pki_types::CertificateDer::from(cert_der.to_vec()))
            .unwrap();
        let provider = test_rustls_provider();
        let tls_config = rustls::ClientConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_root_certificates(root_store)
            .with_no_client_auth();
        MakeRustlsConnect::new(tls_config)
    }

    async fn query_ssl_active(pool: &PooledConnection) -> bool {
        pool.query_scalar(
            "SELECT ssl FROM pg_stat_ssl WHERE pid = pg_backend_pid()",
            &[],
        )
        .await
        .unwrap()
    }

    #[tokio::test]
    async fn test_sslmode_require_verify_ca_and_verify_full_fail_on_plaintext_server() {
        let port = plain_postgres().get_host_port_ipv4(5432);
        let ca_pem = tls_postgres().ca_pem_path.to_str().unwrap();

        for (label, query) in [
            ("require", "sslmode=require".to_string()),
            (
                "verify-ca",
                format!("sslmode=verify-ca&sslrootcert={ca_pem}"),
            ),
            ("verify-full", "sslmode=verify-full".to_string()),
            ("sslrootcert=system", "sslrootcert=system".to_string()),
        ] {
            let url = format!(
                "postgres://postgres:postgres@127.0.0.1:{port}/postgres?{query}&connect_timeout=5"
            );
            let pool = PooledConnection::from_url(&url).unwrap();
            let err = pool
                .get()
                .await
                .expect_err("required TLS modes must fail against a server without TLS");
            assert_tls_failure(&err, &format!("{label} on plaintext server"));
        }
    }

    #[tokio::test]
    async fn test_sslmode_matrix_against_real_tls_postgres() {
        let fixture = tls_postgres();
        let port = fixture.container.get_host_port_ipv4(5432);
        let ca_pem = fixture.ca_pem_path.to_str().unwrap();
        let other_ca_pem = fixture.other_ca_pem_path.to_str().unwrap();
        let tls = custom_rustls_connector(&fixture.cert_der);

        // 1. Omitted sslmode stays plaintext (NoTls) even with tls-rustls enabled (purely additive)
        let url_omitted =
            format!("postgres://postgres:postgres@localhost:{port}/postgres?connect_timeout=5");
        let pool_omitted = PooledConnection::from_url(&url_omitted).unwrap();
        assert!(
            !query_ssl_active(&pool_omitted).await,
            "omitted sslmode must remain plaintext even when tls-rustls is enabled"
        );

        // 2. sslmode=disable connects without TLS even when the server supports SSL
        let url_disable = format!(
            "postgres://postgres:postgres@localhost:{port}/postgres?sslmode=disable&connect_timeout=5"
        );
        let pool_disable = PooledConnection::from_url(&url_disable).unwrap();
        assert!(
            !query_ssl_active(&pool_disable).await,
            "sslmode=disable must not negotiate TLS"
        );

        // 3. sslmode=prefer connects over TLS against self-signed/private-CA server without failing cert check
        let url_prefer = format!(
            "postgres://postgres:postgres@localhost:{port}/postgres?sslmode=prefer&connect_timeout=5"
        );
        let pool_prefer = PooledConnection::from_url(&url_prefer).unwrap();
        assert!(
            query_ssl_active(&pool_prefer).await,
            "sslmode=prefer must negotiate encrypted TLS against private-CA server"
        );

        // 4. sslmode=require without sslrootcert encrypts without verifying CA
        let url_require = format!(
            "postgres://postgres:postgres@localhost:{port}/postgres?sslmode=require&connect_timeout=5"
        );
        let pool_require = PooledConnection::from_url(&url_require).unwrap();
        assert!(
            query_ssl_active(&pool_require).await,
            "sslmode=require without sslrootcert must encrypt without CA verification"
        );

        // 5. sslmode=require WITH sslrootcert behaves like verify-ca (matches libpq):
        //    accepts valid CA even when hostname (127.0.0.1) is not in SAN, rejects wrong CA.
        let url_require_ca = format!(
            "postgres://postgres:postgres@127.0.0.1:{port}/postgres\
             ?sslmode=require&sslrootcert={ca_pem}&connect_timeout=5"
        );
        let pool_require_ca = PooledConnection::from_url(&url_require_ca).unwrap();
        assert!(
            query_ssl_active(&pool_require_ca).await,
            "sslmode=require with matching sslrootcert must succeed like verify-ca"
        );

        let url_require_wrong_ca = format!(
            "postgres://postgres:postgres@localhost:{port}/postgres\
             ?sslmode=require&sslrootcert={other_ca_pem}&connect_timeout=5"
        );
        let pool_require_wrong_ca = PooledConnection::from_url(&url_require_wrong_ca).unwrap();
        let err_req_wrong = pool_require_wrong_ca
            .get()
            .await
            .expect_err("sslmode=require with wrong sslrootcert must fail");
        assert_tls_failure(&err_req_wrong, "sslmode=require with wrong sslrootcert");

        // 6. sslmode=verify-ca with sslrootcert succeeds even when hostname (127.0.0.1) mismatches SAN
        let url_verify_ca = format!(
            "postgres://postgres:postgres@127.0.0.1:{port}/postgres\
             ?sslmode=verify-ca&sslrootcert={ca_pem}&connect_timeout=5"
        );
        let pool_verify_ca = PooledConnection::from_url(&url_verify_ca).unwrap();
        assert!(
            query_ssl_active(&pool_verify_ca).await,
            "sslmode=verify-ca with sslrootcert must verify CA chain and skip hostname check"
        );

        //    verify-ca with unrelated sslrootcert rejects the server certificate
        let url_verify_ca_wrong = format!(
            "postgres://postgres:postgres@localhost:{port}/postgres\
             ?sslmode=verify-ca&sslrootcert={other_ca_pem}&connect_timeout=5"
        );
        let pool_verify_ca_wrong = PooledConnection::from_url(&url_verify_ca_wrong).unwrap();
        let err_verify_ca_wrong = pool_verify_ca_wrong
            .get()
            .await
            .expect_err("sslmode=verify-ca with unrelated sslrootcert must reject cert");
        assert_tls_failure(
            &err_verify_ca_wrong,
            "sslmode=verify-ca with unrelated sslrootcert",
        );

        //    verify-ca without explicit PEM sslrootcert is rejected fail-closed at parse/build time
        let url_verify_ca_default = format!(
            "postgres://postgres:postgres@localhost:{port}/postgres?sslmode=verify-ca&connect_timeout=5"
        );
        let err_verify_ca_default = PooledConnection::from_url(&url_verify_ca_default)
            .expect_err("sslmode=verify-ca without sslrootcert must fail with UrlParse");
        assert!(matches!(err_verify_ca_default, Error::UrlParse(_)));

        // 7. sslmode=verify-full without sslrootcert rejects private-CA / self-signed cert
        let url_verify_full_default = format!(
            "postgres://postgres:postgres@localhost:{port}/postgres?sslmode=verify-full&connect_timeout=5"
        );
        let pool_verify_full_default =
            PooledConnection::from_url(&url_verify_full_default).unwrap();
        let err_full_default = pool_verify_full_default
            .get()
            .await
            .expect_err("sslmode=verify-full with default webpki roots must reject untrusted cert");
        assert_tls_failure(
            &err_full_default,
            "sslmode=verify-full with default webpki roots",
        );

        // 8. sslmode=verify-full with matching sslrootcert AND matching hostname (localhost) succeeds
        let url_verify_full_ok = format!(
            "postgres://postgres:postgres@localhost:{port}/postgres\
             ?sslmode=verify-full&sslrootcert={ca_pem}&connect_timeout=5"
        );
        let pool_verify_full_ok = PooledConnection::from_url(&url_verify_full_ok).unwrap();
        assert!(
            query_ssl_active(&pool_verify_full_ok).await,
            "sslmode=verify-full with matching sslrootcert and hostname must succeed"
        );

        // 9. sslmode=verify-full with matching sslrootcert but mismatched hostname (127.0.0.1 not in SAN) fails
        let url_verify_full_mismatch = format!(
            "postgres://postgres:postgres@127.0.0.1:{port}/postgres\
             ?sslmode=verify-full&sslrootcert={ca_pem}&connect_timeout=5"
        );
        let pool_verify_full_mismatch =
            PooledConnection::from_url(&url_verify_full_mismatch).unwrap();
        let err_mismatch = pool_verify_full_mismatch
            .get()
            .await
            .expect_err("sslmode=verify-full must reject hostname mismatch even with trusted CA");
        assert_tls_failure(&err_mismatch, "sslmode=verify-full hostname mismatch");

        // 10. Custom TLS connector via from_url_with_tls and from_config_with_tls succeeds over TLS
        let url_custom = format!(
            "postgres://postgres:postgres@localhost:{port}/postgres?sslmode=verify-full&connect_timeout=5"
        );
        let pool_custom = PooledConnection::from_url_with_tls(&url_custom, tls.clone()).unwrap();
        assert!(
            query_ssl_active(&pool_custom).await,
            "from_url_with_tls connection must be encrypted with TLS"
        );

        let mut config = Config::new();
        config.host = Some("localhost".to_string());
        config.port = Some(port);
        config.user = Some("postgres".to_string());
        config.password = Some("postgres".to_string());
        config.dbname = Some("postgres".to_string());
        config.ssl_mode = Some(deadpool_postgres::SslMode::Require);
        let pool_cfg = PooledConnection::from_config_with_tls(config, tls.clone()).unwrap();
        assert!(
            query_ssl_active(&pool_cfg).await,
            "from_config_with_tls connection must be encrypted with TLS"
        );

        // 11. verify-full + sslrootcert=system + sslnegotiation=direct (hosted PostgreSQL URI format):
        //     - from_url maps sslrootcert=system to bundled webpki-roots and accepts sslnegotiation=direct
        //       (falling back to standard SSLRequest); against this container's self-signed CA it must
        //       fail certificate verification rather than disabling verification.
        //     - Because the ephemeral test container's self-signed CA is not in Mozilla webpki-roots,
        //       we also verify the exact same URI succeeds over TLS via from_url_with_tls with the
        //       container's CA connector.
        let url_system_direct = format!(
            "postgresql://postgres:postgres@localhost:{port}/postgres\
             ?sslmode=verify-full&sslrootcert=system&sslnegotiation=direct&connect_timeout=5"
        );
        let pool_system_direct = PooledConnection::from_url(&url_system_direct).unwrap();
        let err_system_direct = pool_system_direct
            .get()
            .await
            .expect_err("verify-full + sslrootcert=system must reject untrusted self-signed CA");
        assert_tls_failure(
            &err_system_direct,
            "sslmode=verify-full&sslrootcert=system&sslnegotiation=direct",
        );

        let pool_system_direct_custom =
            PooledConnection::from_url_with_tls(&url_system_direct, tls).unwrap();
        assert!(
            query_ssl_active(&pool_system_direct_custom).await,
            "from_url_with_tls must accept sslrootcert=system & sslnegotiation=direct and connect over TLS"
        );

        // 12. Real SCRAM-SHA-256-PLUS channel_binding handshake over TLS:
        //     - sslmode=require&channel_binding=require completes a real TLS + tls-server-end-point
        //       channel-binding handshake against PostgreSQL (ssl = true).
        //     - sslmode=disable&channel_binding=require fails authentication because plaintext
        //       cannot satisfy required channel binding.
        let url_cb_require = format!(
            "postgresql://postgres:postgres@localhost:{port}/postgres\
             ?sslmode=require&channel_binding=require&connect_timeout=5"
        );
        let pool_cb_require = PooledConnection::from_url(&url_cb_require).unwrap();
        assert!(
            query_ssl_active(&pool_cb_require).await,
            "sslmode=require&channel_binding=require must succeed over TLS with SCRAM-SHA-256-PLUS"
        );

        let url_cb_prefer = format!(
            "postgresql://postgres:postgres@localhost:{port}/postgres\
             ?sslmode=require&channel_binding=prefer&connect_timeout=5"
        );
        let pool_cb_prefer = PooledConnection::from_url(&url_cb_prefer).unwrap();
        assert!(
            query_ssl_active(&pool_cb_prefer).await,
            "sslmode=require&channel_binding=prefer must connect over TLS"
        );

        let url_cb_disable_fail = format!(
            "postgresql://postgres:postgres@localhost:{port}/postgres\
             ?sslmode=disable&channel_binding=require&connect_timeout=5"
        );
        let pool_cb_disable_fail = PooledConnection::from_url(&url_cb_disable_fail).unwrap();
        let cb_err = pool_cb_disable_fail
            .get()
            .await
            .expect_err("sslmode=disable&channel_binding=require must fail authentication");
        let cb_err_chain = format_error_chain(&cb_err).to_lowercase();
        assert!(
            matches!(cb_err, Error::Pool(_)) && cb_err_chain.contains("channel binding"),
            "expected channel-binding auth error over plaintext, got: {cb_err_chain}"
        );
    }
}
