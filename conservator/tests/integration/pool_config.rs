//! Integration tests for `PooledConnection::from_url_with_pool_config`: the pool size, wait
//! timeout, and recycling method passed alongside a URL take effect on a real PostgreSQL server.

use conservator::{Error, Executor, PooledConnection};
use deadpool_postgres::{
    ManagerConfig, PoolConfig, PoolError, RecyclingMethod, TimeoutType, Timeouts,
};
use std::sync::OnceLock;
use std::time::Duration;
use testcontainers::{Container, clients::Cli};
use testcontainers_modules::postgres::Postgres;

static DOCKER: OnceLock<Cli> = OnceLock::new();
static CONTAINER: OnceLock<Container<'static, Postgres>> = OnceLock::new();

fn database_url() -> String {
    let docker = DOCKER.get_or_init(Cli::default);
    let container = CONTAINER.get_or_init(|| docker.run(Postgres::default()));
    let port = container.get_host_port_ipv4(5432);
    format!("postgres://postgres:postgres@127.0.0.1:{port}/postgres?sslmode=disable")
}

/// A pool with exactly one connection, so every checkout reuses the same server session.
fn single_connection_pool(recycling_method: RecyclingMethod) -> PooledConnection {
    let mut pool_config = PoolConfig::new(1);
    pool_config.timeouts = Timeouts {
        wait: Some(Duration::from_millis(200)),
        create: Some(Duration::from_secs(10)),
        recycle: Some(Duration::from_secs(10)),
    };
    PooledConnection::from_url_with_pool_config(
        &database_url(),
        pool_config,
        ManagerConfig { recycling_method },
    )
    .unwrap()
}

/// Set a session parameter on one checkout, then read it and the backend PID on the next.
async fn session_setting_after_recycle(pool: &PooledConnection) -> (String, bool) {
    let first_pid: i32 = {
        let conn = pool.get().await.unwrap();
        conn.client()
            .batch_execute("SET statement_timeout = '12345ms'")
            .await
            .unwrap();
        conn.query_scalar("SELECT pg_backend_pid()", &[])
            .await
            .unwrap()
    };
    let conn = pool.get().await.unwrap();
    let second_pid: i32 = conn
        .query_scalar("SELECT pg_backend_pid()", &[])
        .await
        .unwrap();
    let statement_timeout: String = conn
        .query_scalar("SHOW statement_timeout", &[])
        .await
        .unwrap();
    (statement_timeout, first_pid == second_pid)
}

#[tokio::test]
async fn test_from_url_with_pool_config_max_size_and_wait_timeout() {
    let pool = single_connection_pool(RecyclingMethod::Fast);
    assert_eq!(pool.max_size(), 1);
    assert_eq!(pool.timeouts().wait, Some(Duration::from_millis(200)));

    let held = pool.get().await.unwrap();
    let one: i32 = held.query_scalar("SELECT 1", &[]).await.unwrap();
    assert_eq!(one, 1);

    // The only connection is checked out, so the next checkout gives up after `wait`
    let err = pool
        .get()
        .await
        .expect_err("second checkout must time out while the only connection is held");
    assert!(
        matches!(err, Error::Pool(PoolError::Timeout(TimeoutType::Wait))),
        "expected a wait timeout, got {err:?}"
    );
    assert_eq!(pool.pool().status().size, 1);

    drop(held);
    let conn = pool.get().await.unwrap();
    let two: i32 = conn.query_scalar("SELECT 2", &[]).await.unwrap();
    assert_eq!(two, 2);
}

#[tokio::test]
async fn test_from_url_with_pool_config_recycling_method_takes_effect() {
    // `Fast` (the default) only checks `is_closed`, so session settings survive a checkout
    let fast = single_connection_pool(RecyclingMethod::Fast);
    assert_eq!(fast.recycling_method(), Some(&RecyclingMethod::Fast));
    let (statement_timeout, same_session) = session_setting_after_recycle(&fast).await;
    assert!(same_session, "max_size = 1 must reuse the same connection");
    assert_eq!(statement_timeout, "12345ms");

    // `Clean` runs `RESET ALL` (among others) before handing the connection out again
    let clean = single_connection_pool(RecyclingMethod::Clean);
    assert_eq!(clean.recycling_method(), Some(&RecyclingMethod::Clean));
    let (statement_timeout, same_session) = session_setting_after_recycle(&clean).await;
    assert!(same_session, "max_size = 1 must reuse the same connection");
    assert_eq!(statement_timeout, "0");
}

#[tokio::test]
async fn test_from_url_default_pool_settings_unchanged() {
    let pool = PooledConnection::from_url(&database_url()).unwrap();
    assert_eq!(pool.recycling_method(), Some(&RecyclingMethod::Fast));
    assert_eq!(pool.max_size(), PoolConfig::default().max_size);
    assert_eq!(pool.timeouts().wait, None);

    let (statement_timeout, same_session) = session_setting_after_recycle(&pool).await;
    assert!(same_session, "an idle connection must be reused");
    assert_eq!(statement_timeout, "12345ms");
}
