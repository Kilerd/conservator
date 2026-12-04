//! Integration tests for `PooledConnection::from_url_with_pool_config`: the pool size, wait
//! timeout, and recycling method passed alongside a URL take effect on a real PostgreSQL server;
//! and for `Connection::discard`, which takes a connection out of the pool for good (the slot is
//! free at once; the session ends once no reply is pending on it).

use conservator::{Connection, Error, Executor, PooledConnection};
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

async fn backend_pid(conn: &Connection) -> i32 {
    conn.query_scalar("SELECT pg_backend_pid()", &[])
        .await
        .unwrap()
}

/// Wait until the server no longer lists the session `pid`.
async fn wait_until_session_ends(pool: &PooledConnection, pid: i32) {
    for _ in 0..100 {
        let conn = pool.get().await.unwrap();
        let alive: i64 = conn
            .query_scalar(
                "SELECT count(*) FROM pg_stat_activity WHERE pid = $1",
                &[&pid],
            )
            .await
            .unwrap();
        if alive == 0 {
            return;
        }
        drop(conn);
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("session {pid} is still open on the server");
}

#[tokio::test]
async fn test_discard_takes_the_connection_out_of_the_pool() {
    let pool = PooledConnection::from_url_with_pool_config(
        &database_url(),
        PoolConfig::new(2),
        ManagerConfig::default(),
    )
    .unwrap();
    let conn = pool.get().await.unwrap();
    let discarded = backend_pid(&conn).await;
    let status = pool.pool().status();
    assert_eq!((status.size, status.available), (1, 0));

    conn.discard();
    let status = pool.pool().status();
    assert_eq!(
        (status.size, status.available),
        (0, 0),
        "a discarded connection must not go back to the pool"
    );

    // The next checkout opens a new session, and the discarded one is closed on the server.
    let conn = pool.get().await.unwrap();
    assert_ne!(backend_pid(&conn).await, discarded);
    assert_eq!(pool.pool().status().size, 1);
    drop(conn);
    wait_until_session_ends(&pool, discarded).await;

    // A connection returned normally is reused, for comparison.
    let conn = pool.get().await.unwrap();
    let kept = backend_pid(&conn).await;
    drop(conn);
    let conn = pool.get().await.unwrap();
    assert_eq!(backend_pid(&conn).await, kept);
}

#[tokio::test]
async fn test_discard_frees_the_slot_of_a_full_pool() {
    // One connection and a 200ms wait: a held connection makes `get()` time out.
    let pool = single_connection_pool(RecyclingMethod::Fast);
    let conn = pool.get().await.unwrap();
    let discarded = backend_pid(&conn).await;

    conn.discard();
    let conn = pool
        .get()
        .await
        .expect("the discarded connection's slot is free at once");
    assert_ne!(backend_pid(&conn).await, discarded);
    assert_eq!(pool.pool().status().size, 1);
}

#[tokio::test]
async fn test_discard_with_a_commit_in_flight_frees_the_slot_but_the_commit_still_applies() {
    let pool = PooledConnection::from_url_with_pool_config(
        &database_url(),
        PoolConfig::new(2),
        ManagerConfig::default(),
    )
    .unwrap();
    // A deferred constraint trigger that sleeps 1s: COMMIT takes about 1s on the server.
    let table = format!("discard_slow_commit_{}", uuid::Uuid::new_v4().simple());
    pool.get()
        .await
        .unwrap()
        .client()
        .batch_execute(&format!(
            "CREATE TABLE {table} (id INT);
             CREATE FUNCTION {table}_sleep() RETURNS trigger LANGUAGE plpgsql AS $$
             BEGIN
                 PERFORM pg_sleep(1);
                 RETURN NULL;
             END $$;
             CREATE CONSTRAINT TRIGGER {table}_slow_commit AFTER INSERT ON {table}
                 DEFERRABLE INITIALLY DEFERRED FOR EACH ROW EXECUTE FUNCTION {table}_sleep();"
        ))
        .await
        .unwrap();

    let mut conn = pool.get().await.unwrap();
    let pid = backend_pid(&conn).await;
    let tx = conn.begin().await.unwrap();
    tx.execute(&format!("INSERT INTO {table} VALUES (1)"), &[])
        .await
        .unwrap();
    let outcome = tokio::time::timeout(Duration::from_millis(100), tx.commit()).await;
    assert!(outcome.is_err(), "COMMIT must still be running after 100ms");

    let size = pool.pool().status().size;
    conn.discard();
    let discarded_at = std::time::Instant::now();
    // The slot is free at once...
    assert_eq!(pool.pool().status().size, size - 1);
    let other = tokio::time::timeout(Duration::from_millis(500), pool.get())
        .await
        .expect("get() does not wait for the discarded session")
        .unwrap();
    assert_ne!(backend_pid(&other).await, pid);
    // ...but the discarded session is still on the server, completing its COMMIT.
    let alive: i64 = other
        .query_scalar(
            "SELECT count(*) FROM pg_stat_activity WHERE pid = $1",
            &[&pid],
        )
        .await
        .unwrap();
    assert_eq!(
        alive, 1,
        "the session stays open until its COMMIT is answered"
    );
    drop(other);

    wait_until_session_ends(&pool, pid).await;
    let lived = discarded_at.elapsed();
    assert!(
        lived >= Duration::from_millis(500),
        "the session ended {lived:?} after the discard, before its COMMIT could finish"
    );
    // The COMMIT whose wait was abandoned was applied: its outcome was unknown, not rolled back.
    let rows: i64 = pool
        .get()
        .await
        .unwrap()
        .query_scalar(&format!("SELECT count(*) FROM {table}"), &[])
        .await
        .unwrap();
    assert_eq!(rows, 1);
}

#[tokio::test]
async fn test_discard_ends_an_open_transaction_on_the_server() {
    let pool = PooledConnection::from_url_with_pool_config(
        &database_url(),
        PoolConfig::new(2),
        ManagerConfig::default(),
    )
    .unwrap();
    let table = format!("discard_probe_{}", uuid::Uuid::new_v4().simple());
    pool.get()
        .await
        .unwrap()
        .client()
        .batch_execute(&format!("CREATE TABLE {table} (id INT)"))
        .await
        .unwrap();

    let mut conn = pool.get().await.unwrap();
    let pid = backend_pid(&conn).await;
    let tx = conn.begin().await.unwrap();
    tx.execute(&format!("INSERT INTO {table} VALUES (1)"), &[])
        .await
        .unwrap();
    // Abandoned without COMMIT or ROLLBACK, so nothing is in flight when the connection is
    // discarded: the session closes right away.
    std::mem::forget(tx);
    conn.discard();
    wait_until_session_ends(&pool, pid).await;

    // The session's transaction was rolled back: nothing committed, no lock left behind.
    let other = pool.get().await.unwrap();
    other
        .client()
        .batch_execute(&format!(
            "BEGIN; LOCK TABLE {table} IN ACCESS EXCLUSIVE MODE NOWAIT; COMMIT"
        ))
        .await
        .expect("the discarded session holds no lock");
    let rows: i64 = other
        .query_scalar(&format!("SELECT count(*) FROM {table}"), &[])
        .await
        .unwrap();
    assert_eq!(rows, 0);
}
