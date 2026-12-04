//! Migration system integration tests

use conservator::{
    AppliedInfo, MigrateError, MigrateReport, Migration, Migrator, PooledConnection,
};
use deadpool_postgres::{Config, PoolConfig};
use std::sync::OnceLock;
use std::sync::atomic::{AtomicU32, Ordering};
use testcontainers::{Container, clients::Cli};
use testcontainers_modules::postgres::Postgres;

// Shared Docker client and container
static DOCKER: OnceLock<Cli> = OnceLock::new();
static CONTAINER: OnceLock<Container<'static, Postgres>> = OnceLock::new();
static DB_COUNTER: AtomicU32 = AtomicU32::new(0);

fn get_container() -> &'static Container<'static, Postgres> {
    let docker = DOCKER.get_or_init(Cli::default);
    CONTAINER.get_or_init(|| docker.run(Postgres::default()))
}

async fn setup_test_db() -> PooledConnection {
    setup_test_db_with_pool_size(2).await
}

async fn setup_test_db_with_pool_size(max_size: usize) -> PooledConnection {
    let container = get_container();
    let port = container.get_host_port_ipv4(5432);
    let db_num = DB_COUNTER.fetch_add(1, Ordering::SeqCst);
    let db_name = format!("migrate_integration_test_{}", db_num);

    // Create database
    // Use small pool size (2) for tests to avoid "too many clients" error in CI
    let mut admin_config = Config::new();
    admin_config.host = Some("localhost".to_string());
    admin_config.port = Some(port);
    admin_config.user = Some("postgres".to_string());
    admin_config.password = Some("postgres".to_string());
    admin_config.dbname = Some("postgres".to_string());
    admin_config.pool = Some(PoolConfig {
        max_size: 2,
        ..Default::default()
    });
    let admin_pool = PooledConnection::from_config(admin_config).unwrap();
    let conn = admin_pool.get().await.unwrap();

    use std::ops::Deref;
    let client: &tokio_postgres::Client = conn.client().deref();
    let _ = client
        .execute(&format!("DROP DATABASE IF EXISTS \"{}\"", db_name), &[])
        .await;
    client
        .execute(&format!("CREATE DATABASE \"{}\"", db_name), &[])
        .await
        .unwrap();
    drop(conn);

    // Connect to test database
    // Use small pool size (2) for tests to avoid "too many clients" error in CI
    let mut test_config = Config::new();
    test_config.host = Some("localhost".to_string());
    test_config.port = Some(port);
    test_config.user = Some("postgres".to_string());
    test_config.password = Some("postgres".to_string());
    test_config.dbname = Some(db_name);
    test_config.pool = Some(PoolConfig {
        max_size,
        ..Default::default()
    });
    PooledConnection::from_config(test_config).unwrap()
}

#[tokio::test]
async fn test_empty_migrator() {
    let pool = setup_test_db().await;
    let mut conn = pool.get().await.unwrap();

    let migrator = Migrator::new();
    let report = migrator.run(&mut conn).await.unwrap();

    assert_eq!(report.skipped, 0);
    assert_eq!(report.applied.len(), 0);
}

#[tokio::test]
async fn test_single_migration() {
    let pool = setup_test_db().await;
    let mut conn = pool.get().await.unwrap();

    let mut migrator = Migrator::new();
    migrator.add_migration(Migration::new(
        1,
        "create users table",
        "CREATE TABLE users (id SERIAL PRIMARY KEY, name TEXT NOT NULL)",
    ));

    let report = migrator.run(&mut conn).await.unwrap();

    assert_eq!(report.applied.len(), 1);
    assert_eq!(report.applied[0].version, 1);
    assert_eq!(report.applied[0].description, "create users table");

    // Verify table exists
    use std::ops::Deref;
    let client: &tokio_postgres::Client = conn.client().deref();
    let row = client
        .query_one(
            "SELECT COUNT(*) FROM information_schema.tables WHERE table_name = 'users'",
            &[],
        )
        .await
        .unwrap();
    let count: i64 = row.get(0);
    assert_eq!(count, 1);
}

#[tokio::test]
async fn test_multiple_migrations() {
    let pool = setup_test_db().await;
    let mut conn = pool.get().await.unwrap();

    let mut migrator = Migrator::new();
    migrator.add_migration(Migration::new(
        1,
        "create users",
        "CREATE TABLE users (id SERIAL PRIMARY KEY, name TEXT)",
    ));
    migrator.add_migration(Migration::new(
        2,
        "add email column",
        "ALTER TABLE users ADD COLUMN email TEXT",
    ));
    migrator.add_migration(Migration::new(
        3,
        "create posts",
        "CREATE TABLE posts (id SERIAL PRIMARY KEY, user_id INT REFERENCES users(id))",
    ));

    let report = migrator.run(&mut conn).await.unwrap();

    assert_eq!(report.applied.len(), 3);
    assert_eq!(report.applied[0].version, 1);
    assert_eq!(report.applied[1].version, 2);
    assert_eq!(report.applied[2].version, 3);
}

#[tokio::test]
async fn test_idempotent_migration() {
    let pool = setup_test_db().await;
    let mut conn = pool.get().await.unwrap();

    let mut migrator = Migrator::new();
    migrator.add_migration(Migration::new(
        1,
        "create table",
        "CREATE TABLE test_table (id INT)",
    ));

    // First run
    let report1 = migrator.run(&mut conn).await.unwrap();
    assert_eq!(report1.applied.len(), 1);

    // Second run - should skip
    let report2 = migrator.run(&mut conn).await.unwrap();
    assert_eq!(report2.applied.len(), 0);
    assert_eq!(report2.skipped, 1);
}

#[tokio::test]
async fn test_checksum_mismatch() {
    let pool = setup_test_db().await;
    let mut conn = pool.get().await.unwrap();

    // First run with original migration
    let mut migrator1 = Migrator::new();
    migrator1.add_migration(Migration::new(
        1,
        "create table",
        "CREATE TABLE test_table (id INT)",
    ));
    migrator1.run(&mut conn).await.unwrap();

    // Second run with modified migration
    let mut migrator2 = Migrator::new();
    migrator2.add_migration(Migration::new(
        1,
        "create table",
        "CREATE TABLE test_table (id BIGINT)", // Changed!
    ));

    let result = migrator2.run(&mut conn).await;
    assert!(matches!(
        result,
        Err(conservator::MigrateError::ChecksumMismatch(1))
    ));
}

#[tokio::test]
async fn test_missing_source_migration() {
    let pool = setup_test_db().await;
    let mut conn = pool.get().await.unwrap();

    // Run migrations 1 and 2
    let mut migrator1 = Migrator::new();
    migrator1.add_migration(Migration::new(1, "first", "SELECT 1"));
    migrator1.add_migration(Migration::new(2, "second", "SELECT 2"));
    migrator1.run(&mut conn).await.unwrap();

    // Run with only migration 1 (migration 2 is missing)
    let mut migrator2 = Migrator::new();
    migrator2.add_migration(Migration::new(1, "first", "SELECT 1"));

    let result = migrator2.run(&mut conn).await;
    assert!(matches!(
        result,
        Err(conservator::MigrateError::MissingSource(2))
    ));
}

#[tokio::test]
async fn test_ignore_missing_source() {
    let pool = setup_test_db().await;
    let mut conn = pool.get().await.unwrap();

    // Run migrations 1 and 2
    let mut migrator1 = Migrator::new();
    migrator1.add_migration(Migration::new(1, "first", "SELECT 1"));
    migrator1.add_migration(Migration::new(2, "second", "SELECT 2"));
    migrator1.run(&mut conn).await.unwrap();

    // Run with only migration 1, but ignore missing
    let mut migrator2 = Migrator::new();
    migrator2.set_ignore_missing(true);
    migrator2.add_migration(Migration::new(1, "first", "SELECT 1"));

    let result = migrator2.run(&mut conn).await;
    assert!(result.is_ok());
}

#[tokio::test]
async fn test_migrations_table_created() {
    let pool = setup_test_db().await;
    let mut conn = pool.get().await.unwrap();

    let migrator = Migrator::new();
    migrator.run(&mut conn).await.unwrap();

    // Verify migrations table exists
    use std::ops::Deref;
    let client: &tokio_postgres::Client = conn.client().deref();
    let row = client
        .query_one(
            "SELECT COUNT(*) FROM information_schema.tables WHERE table_name = '_conservator_migrations'",
            &[],
        )
        .await
        .unwrap();
    let count: i64 = row.get(0);
    assert_eq!(count, 1);
}

#[tokio::test]
async fn test_migration_report_display() {
    let report = MigrateReport {
        skipped: 2,
        applied: vec![
            AppliedInfo {
                version: 3,
                description: "add column".to_string(),
                duration: std::time::Duration::from_millis(15),
            },
            AppliedInfo {
                version: 4,
                description: "create index".to_string(),
                duration: std::time::Duration::from_millis(42),
            },
        ],
    };

    let display = format!("{}", report);
    assert!(display.contains("Applied 2 migration(s)"));
    assert!(display.contains("3 - add column"));
    assert!(display.contains("4 - create index"));
}

#[tokio::test]
async fn test_migration_ordering() {
    let pool = setup_test_db().await;
    let mut conn = pool.get().await.unwrap();

    // Add migrations out of order
    let mut migrator = Migrator::new();
    migrator.add_migration(Migration::new(3, "third", "SELECT 3"));
    migrator.add_migration(Migration::new(1, "first", "SELECT 1"));
    migrator.add_migration(Migration::new(2, "second", "SELECT 2"));

    let report = migrator.run(&mut conn).await.unwrap();

    // Should be applied in order
    assert_eq!(report.applied[0].version, 1);
    assert_eq!(report.applied[1].version, 2);
    assert_eq!(report.applied[2].version, 3);
}

fn fixture_dir() -> &'static str {
    concat!(env!("CARGO_MANIFEST_DIR"), "/tests/migrations")
}

async fn count(conn: &conservator::Connection, sql: &str) -> i64 {
    use std::ops::Deref;
    let client: &tokio_postgres::Client = conn.client().deref();
    client.query_one(sql, &[]).await.unwrap().get(0)
}

#[test]
fn test_embed_migrations_matches_from_path() {
    let embedded = conservator::embed_migrations!("tests/migrations");
    let from_disk = Migrator::from_path(fixture_dir()).unwrap();

    let summary = |migrator: &Migrator| {
        migrator
            .migrations()
            .iter()
            .map(|m| {
                (
                    m.version,
                    m.description.clone(),
                    m.sql.clone(),
                    m.checksum.clone(),
                )
            })
            .collect::<Vec<_>>()
    };
    assert_eq!(summary(&embedded), summary(&from_disk));

    // README.md and the .down.sql file are skipped
    let versions: Vec<i64> = embedded.migrations().iter().map(|m| m.version).collect();
    assert_eq!(versions, vec![1, 2]);
    assert_eq!(embedded.migrations()[0].description, "create widgets");
    assert_eq!(embedded.migrations()[1].description, "add widget color");
}

#[tokio::test]
async fn test_embed_migrations_run_then_from_path_validates() {
    let pool = setup_test_db().await;
    let mut conn = pool.get().await.unwrap();

    let report = conservator::embed_migrations!("tests/migrations")
        .run(&mut conn)
        .await
        .unwrap();
    let applied: Vec<i64> = report.applied.iter().map(|a| a.version).collect();
    assert_eq!(applied, vec![1, 2]);
    assert_eq!(
        count(&conn, "SELECT COUNT(*) FROM widgets WHERE color <> 'grey'").await,
        2
    );

    // The checksums recorded from the embedded SQL match the same files read from disk.
    let report = Migrator::from_path(fixture_dir())
        .unwrap()
        .run(&mut conn)
        .await
        .unwrap();
    assert_eq!(report.skipped, 2);
    assert!(!report.has_applied());
}

#[tokio::test]
async fn test_xact_advisory_lock_applies_and_leaves_no_session_lock() {
    let pool = setup_test_db().await;
    let mut conn = pool.get().await.unwrap();

    let mut migrator = conservator::embed_migrations!("tests/migrations");
    migrator.set_use_xact_advisory_lock(true);

    let report = migrator.run(&mut conn).await.unwrap();
    assert_eq!(report.applied.len(), 2);
    assert_eq!(
        count(
            &conn,
            "SELECT COUNT(*) FROM pg_locks WHERE locktype = 'advisory' AND pid = pg_backend_pid()"
        )
        .await,
        0
    );

    let report = migrator.run(&mut conn).await.unwrap();
    assert_eq!(report.skipped, 2);
    assert!(!report.has_applied());
}

#[tokio::test]
async fn test_xact_advisory_lock_serializes_concurrent_runners() {
    let pool = setup_test_db().await;
    let mut conn_a = pool.get().await.unwrap();
    let mut conn_b = pool.get().await.unwrap();

    let mut migrator = Migrator::new();
    migrator.set_use_xact_advisory_lock(true);
    for version in 1..=5 {
        migrator.add_migration(Migration::new(
            version,
            format!("step {version}"),
            format!("CREATE TABLE step_{version} (id INT); SELECT pg_sleep(0.05);"),
        ));
    }

    // Without the lock both runners would try to apply version 1 and one would fail.
    let (a, b) = tokio::join!(migrator.run(&mut conn_a), migrator.run(&mut conn_b));
    let (a, b) = (a.unwrap(), b.unwrap());
    assert_eq!(a.applied.len() + b.applied.len(), 5);
    assert_eq!(a.skipped + b.skipped, 5);
    assert_eq!(
        count(
            &conn_a,
            "SELECT COUNT(*) FROM _conservator_migrations WHERE success"
        )
        .await,
        5
    );
}

#[tokio::test]
async fn test_xact_advisory_lock_detects_checksum_mismatch() {
    let pool = setup_test_db().await;
    let mut conn = pool.get().await.unwrap();

    let mut original = Migrator::new();
    original.set_use_xact_advisory_lock(true);
    original.add_migration(Migration::new(1, "create", "CREATE TABLE t (id INT)"));
    original.run(&mut conn).await.unwrap();

    let mut modified = Migrator::new();
    modified.set_use_xact_advisory_lock(true);
    modified.add_migration(Migration::new(1, "create", "CREATE TABLE t (id BIGINT)"));
    let err = modified.run(&mut conn).await.unwrap_err();
    assert!(matches!(err, MigrateError::ChecksumMismatch(1)));
}

#[tokio::test]
async fn test_xact_advisory_lock_failure_keeps_earlier_and_skips_later_migrations() {
    let pool = setup_test_db().await;
    let mut conn = pool.get().await.unwrap();

    let mut migrator = Migrator::new();
    migrator.set_use_xact_advisory_lock(true);
    migrator.add_migration(Migration::new(1, "first", "CREATE TABLE first_ok (id INT)"));
    migrator.add_migration(Migration::new(
        2,
        "broken",
        "CREATE TABLE second_broken (id INT); SELECT * FROM missing_table",
    ));
    migrator.add_migration(Migration::new(
        3,
        "third",
        "CREATE TABLE third_never (id INT)",
    ));

    let err = migrator.run(&mut conn).await.unwrap_err();
    assert!(matches!(err, MigrateError::Database(_)), "{err}");

    // v1 stays committed, v2 is rolled back without a history row, v3 never runs
    assert_eq!(
        count(&conn, "SELECT COUNT(*) FROM _conservator_migrations").await,
        1
    );
    assert_eq!(
        count(
            &conn,
            "SELECT COUNT(*) FROM _conservator_migrations WHERE version = 1 AND success"
        )
        .await,
        1
    );
    assert_eq!(
        count(
            &conn,
            "SELECT COUNT(*) FROM information_schema.tables \
             WHERE table_name IN ('first_ok', 'second_broken', 'third_never')"
        )
        .await,
        1
    );
}

#[tokio::test]
async fn test_xact_advisory_lock_rechecks_history_after_waiting() {
    // Same key as the migrator's lock
    const MIGRATION_LOCK_ID: i64 = 0x3d32ad9e * 0x636f6e73;

    let pool = setup_test_db_with_pool_size(3).await;
    let holder = pool.get().await.unwrap();
    let mut conn_a = pool.get().await.unwrap();
    let mut conn_b = pool.get().await.unwrap();

    use std::ops::Deref;
    let holder_client: &tokio_postgres::Client = holder.client().deref();
    holder_client
        .execute("SELECT pg_advisory_lock($1)", &[&MIGRATION_LOCK_ID])
        .await
        .unwrap();

    let mut migrator = Migrator::new();
    migrator.set_use_xact_advisory_lock(true);
    for version in 1..=3 {
        migrator.add_migration(Migration::new(
            version,
            format!("step {version}"),
            format!("CREATE TABLE recheck_{version} (id INT)"),
        ));
    }

    // Release the lock only once both runners wait for it. Their first transactions then run
    // one after the other before any migration is applied, so both start from an empty history
    // and every skip has to come from the re-check under the lock.
    let release = async {
        loop {
            let waiting: i64 = holder_client
                .query_one(
                    "SELECT COUNT(*) FROM pg_locks \
                     WHERE locktype = 'advisory' AND NOT granted \
                     AND database = (SELECT oid FROM pg_database WHERE datname = current_database())",
                    &[],
                )
                .await
                .unwrap()
                .get(0);
            if waiting >= 2 {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        holder_client
            .execute("SELECT pg_advisory_unlock($1)", &[&MIGRATION_LOCK_ID])
            .await
            .unwrap();
    };

    let (a, b, ()) = tokio::join!(
        migrator.run(&mut conn_a),
        migrator.run(&mut conn_b),
        release
    );
    let (a, b) = (a.unwrap(), b.unwrap());
    assert_eq!(a.applied.len() + b.applied.len(), 3);
    assert_eq!(a.skipped + b.skipped, 3);
    assert_eq!(
        count(
            &conn_a,
            "SELECT COUNT(*) FROM _conservator_migrations WHERE success"
        )
        .await,
        3
    );
}
