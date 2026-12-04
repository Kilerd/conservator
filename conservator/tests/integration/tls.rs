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

    // Default (omitted sslmode) and sslmode=prefer both connect to non-TLS Postgres
    for suffix in ["", "?sslmode=disable", "?sslmode=prefer"] {
        let url = format!("postgres://postgres:postgres@127.0.0.1:{port}/postgres{suffix}");
        let pool = PooledConnection::from_url(&url).unwrap();
        let val: i32 = pool.query_scalar("SELECT 1", &[]).await.unwrap();
        assert_eq!(val, 1);
    }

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

#[cfg(feature = "tls-rustls")]
mod rustls_tests {
    use super::*;
    use conservator::MakeRustlsConnect;
    use deadpool_postgres::Config;
    use std::path::PathBuf;
    use std::process::Command;
    use std::sync::Arc;
    use testcontainers::RunnableImage;

    struct TlsPostgresFixture {
        container: Container<'static, Postgres>,
        cert_der: Vec<u8>,
    }

    static TLS_FIXTURE: OnceLock<TlsPostgresFixture> = OnceLock::new();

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

            std::fs::write(
                &ext_path,
                "basicConstraints=critical,CA:FALSE\n\
                 keyUsage=critical,digitalSignature,keyEncipherment\n\
                 extendedKeyUsage=serverAuth\n\
                 subjectAltName=DNS:localhost,IP:127.0.0.1\n",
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
            let init_script = "#!/bin/sh\n\
set -e\n\
cp /tls-certs/server.crt \"$PGDATA/server.crt\"\n\
cp /tls-certs/server.key \"$PGDATA/server.key\"\n\
chmod 600 \"$PGDATA/server.key\"\n\
echo \"ssl = on\" >> \"$PGDATA/postgresql.conf\"\n\
echo \"ssl_cert_file = 'server.crt'\" >> \"$PGDATA/postgresql.conf\"\n\
echo \"ssl_key_file = 'server.key'\" >> \"$PGDATA/postgresql.conf\"\n";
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
            let _ = std::fs::remove_dir_all(&base_dir);

            TlsPostgresFixture {
                container,
                cert_der,
            }
        })
    }

    fn custom_rustls_connector(cert_der: &[u8]) -> MakeRustlsConnect {
        let mut root_store = rustls::RootCertStore::empty();
        root_store
            .add(rustls::pki_types::CertificateDer::from(cert_der.to_vec()))
            .unwrap();
        #[allow(deprecated)]
        let provider = Arc::new(rustls::crypto::ring::default_provider());
        let tls_config = rustls::ClientConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_root_certificates(root_store)
            .with_no_client_auth();
        MakeRustlsConnect::new(tls_config)
    }

    #[tokio::test]
    async fn test_sslmode_require_and_verify_full_fail_on_plaintext_server() {
        let port = plain_postgres().get_host_port_ipv4(5432);

        for mode in ["require", "verify-full"] {
            let url = format!(
                "postgres://postgres:postgres@127.0.0.1:{port}/postgres?sslmode={mode}&connect_timeout=5"
            );
            let pool = PooledConnection::from_url(&url).unwrap();
            let result = pool.get().await;
            assert!(
                result.is_err(),
                "sslmode={mode} must fail against a server without TLS"
            );
        }
    }

    #[tokio::test]
    async fn test_tls_handshake_verified_with_custom_ca_and_rejected_with_default_roots() {
        let fixture = tls_postgres();
        let port = fixture.container.get_host_port_ipv4(5432);
        let tls = custom_rustls_connector(&fixture.cert_der);

        // 1. Custom CA connector + sslmode=verify-full succeeds over TLS
        let url_full = format!(
            "postgres://postgres:postgres@localhost:{port}/postgres?sslmode=verify-full&connect_timeout=5"
        );
        let pool = PooledConnection::from_url_with_tls(&url_full, tls.clone()).unwrap();
        let ssl_active: bool = pool
            .query_scalar(
                "SELECT ssl FROM pg_stat_ssl WHERE pid = pg_backend_pid()",
                &[],
            )
            .await
            .unwrap();
        assert!(ssl_active, "connection must be encrypted with TLS");

        // 2. from_config_with_tls + SslMode::Require succeeds over TLS
        let mut config = Config::new();
        config.host = Some("localhost".to_string());
        config.port = Some(port);
        config.user = Some("postgres".to_string());
        config.password = Some("postgres".to_string());
        config.dbname = Some("postgres".to_string());
        config.ssl_mode = Some(deadpool_postgres::SslMode::Require);
        let pool_cfg = PooledConnection::from_config_with_tls(config, tls).unwrap();
        let ssl_active_cfg: bool = pool_cfg
            .query_scalar(
                "SELECT ssl FROM pg_stat_ssl WHERE pid = pg_backend_pid()",
                &[],
            )
            .await
            .unwrap();
        assert!(
            ssl_active_cfg,
            "config connection must be encrypted with TLS"
        );

        // 3. Default webpki-roots rejects the untrusted self-signed cert for require and verify-full
        for mode in ["require", "verify-full"] {
            let untrusted_url = format!(
                "postgres://postgres:postgres@localhost:{port}/postgres?sslmode={mode}&connect_timeout=5"
            );
            let untrusted_pool = PooledConnection::from_url(&untrusted_url).unwrap();
            assert!(
                untrusted_pool.get().await.is_err(),
                "sslmode={mode} with default webpki roots must reject untrusted self-signed cert"
            );
        }

        // 4. sslmode=disable connects without TLS even when the server supports SSL
        let url_disable = format!(
            "postgres://postgres:postgres@localhost:{port}/postgres?sslmode=disable&connect_timeout=5"
        );
        let plain_pool = PooledConnection::from_url(&url_disable).unwrap();
        let ssl_disabled: bool = plain_pool
            .query_scalar(
                "SELECT ssl FROM pg_stat_ssl WHERE pid = pg_backend_pid()",
                &[],
            )
            .await
            .unwrap();
        assert!(!ssl_disabled, "sslmode=disable must not negotiate TLS");
    }
}
