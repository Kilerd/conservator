//! Integration tests for SelectBuilder row-level locking and Transaction savepoints
//! against real PostgreSQL.

use conservator::{
    Creatable, Domain, Error, Executor, PooledConnection, RowLockStrength, RowLockWait,
};
use deadpool_postgres::{Config, PoolConfig};
use std::sync::OnceLock;
use std::sync::atomic::{AtomicU32, Ordering};
use testcontainers::{Container, clients::Cli};
use testcontainers_modules::postgres::Postgres;
use tokio_postgres::error::SqlState;

static DOCKER: OnceLock<Cli> = OnceLock::new();
static CONTAINER: OnceLock<Container<'static, Postgres>> = OnceLock::new();
static DB_COUNTER: AtomicU32 = AtomicU32::new(0);

fn get_container() -> &'static Container<'static, Postgres> {
    let docker = DOCKER.get_or_init(Cli::default);
    CONTAINER.get_or_init(|| docker.run(Postgres::default()))
}

#[derive(Debug, Clone, Domain)]
#[domain(table = "jobs")]
struct Job {
    #[domain(primary_key)]
    id: i32,
    name: String,
    status: String,
}

#[derive(Debug, Creatable)]
struct CreateJob {
    name: String,
    status: String,
}

async fn setup_test_db() -> PooledConnection {
    let container = get_container();
    let port = container.get_host_port_ipv4(5432);
    let db_num = DB_COUNTER.fetch_add(1, Ordering::SeqCst);
    let db_name = format!("lock_sp_test_{}", db_num);

    let mut admin_config = Config::new();
    admin_config.host = Some("127.0.0.1".to_string());
    admin_config.port = Some(port);
    admin_config.user = Some("postgres".to_string());
    admin_config.password = Some("postgres".to_string());
    admin_config.dbname = Some("postgres".to_string());
    admin_config.pool = Some(PoolConfig {
        max_size: 2,
        ..Default::default()
    });
    let admin_pool = PooledConnection::from_config(admin_config).unwrap();
    admin_pool
        .get()
        .await
        .unwrap()
        .execute(&format!("CREATE DATABASE {}", db_name), &[])
        .await
        .unwrap();

    let mut test_config = Config::new();
    test_config.host = Some("127.0.0.1".to_string());
    test_config.port = Some(port);
    test_config.user = Some("postgres".to_string());
    test_config.password = Some("postgres".to_string());
    test_config.dbname = Some(db_name);
    // Allow multiple concurrent connections for row-locking contention tests
    test_config.pool = Some(PoolConfig {
        max_size: 4,
        ..Default::default()
    });
    let pool = PooledConnection::from_config(test_config).unwrap();

    let conn = pool.get().await.unwrap();
    conn.client()
        .batch_execute(
            "CREATE TABLE jobs (
                id SERIAL PRIMARY KEY,
                name TEXT NOT NULL UNIQUE,
                status TEXT NOT NULL
            )",
        )
        .await
        .unwrap();

    pool
}

fn is_lock_not_available(err: &Error) -> bool {
    matches!(err, Error::Postgres(pg) if pg.code() == Some(&SqlState::LOCK_NOT_AVAILABLE))
}

// ============================================================================
// Row-level locking tests
// ============================================================================

#[tokio::test]
async fn test_for_update_nowait_fails_when_row_locked_and_succeeds_after_commit() {
    let pool = setup_test_db().await;
    let pk = CreateJob {
        name: "job_1".to_string(),
        status: "pending".to_string(),
    }
    .insert::<Job>()
    .returning_pk(&pool)
    .await
    .unwrap();

    let mut conn1 = pool.get().await.unwrap();
    let tx1 = conn1.begin().await.unwrap();

    // Lock row with FOR UPDATE in tx1
    let locked = Job::select()
        .filter(Job::COLUMNS.id.eq(pk))
        .for_update()
        .one(&tx1)
        .await
        .unwrap();
    assert_eq!(locked.id, pk);

    // Concurrent FOR UPDATE NOWAIT from tx2 must immediately fail with 55P03
    let mut conn2 = pool.get().await.unwrap();
    {
        let tx2 = conn2.begin().await.unwrap();
        let err = Job::select()
            .filter(Job::COLUMNS.id.eq(pk))
            .for_update_nowait()
            .one(&tx2)
            .await
            .unwrap_err();
        assert!(
            is_lock_not_available(&err),
            "expected LOCK_NOT_AVAILABLE (55P03), got: {:?}",
            err
        );
        tx2.rollback().await.unwrap();
    }

    // Release lock by committing tx1
    tx1.commit().await.unwrap();

    // Now FOR UPDATE NOWAIT succeeds
    let tx3 = conn2.begin().await.unwrap();
    let acquired = Job::select()
        .filter(Job::COLUMNS.id.eq(pk))
        .for_update_nowait()
        .one(&tx3)
        .await
        .unwrap();
    assert_eq!(acquired.id, pk);
    tx3.commit().await.unwrap();
}

#[tokio::test]
async fn test_for_update_skip_locked_claims_next_unlocked_row() {
    let pool = setup_test_db().await;
    let pk1 = CreateJob {
        name: "queue_1".to_string(),
        status: "pending".to_string(),
    }
    .insert::<Job>()
    .returning_pk(&pool)
    .await
    .unwrap();
    let pk2 = CreateJob {
        name: "queue_2".to_string(),
        status: "pending".to_string(),
    }
    .insert::<Job>()
    .returning_pk(&pool)
    .await
    .unwrap();

    let mut conn1 = pool.get().await.unwrap();
    let tx1 = conn1.begin().await.unwrap();

    let first = Job::select()
        .filter(Job::COLUMNS.status.eq("pending".to_string()))
        .order_by(Job::COLUMNS.id)
        .limit(1)
        .for_update_skip_locked()
        .one(&tx1)
        .await
        .unwrap();
    assert_eq!(first.id, pk1);

    // Second worker skips locked pk1 and claims pk2
    let mut conn2 = pool.get().await.unwrap();
    let tx2 = conn2.begin().await.unwrap();
    let second = Job::select()
        .filter(Job::COLUMNS.status.eq("pending".to_string()))
        .order_by(Job::COLUMNS.id)
        .limit(1)
        .for_update_skip_locked()
        .one(&tx2)
        .await
        .unwrap();
    assert_eq!(second.id, pk2);

    // Third worker sees no unlocked pending rows
    let mut conn3 = pool.get().await.unwrap();
    let tx3 = conn3.begin().await.unwrap();
    let third = Job::select()
        .filter(Job::COLUMNS.status.eq("pending".to_string()))
        .order_by(Job::COLUMNS.id)
        .limit(1)
        .for_update_skip_locked()
        .optional(&tx3)
        .await
        .unwrap();
    assert!(third.is_none());

    tx3.commit().await.unwrap();
    tx2.commit().await.unwrap();
    tx1.commit().await.unwrap();
}

#[tokio::test]
async fn test_for_share_allows_concurrent_share_and_blocks_for_update() {
    let pool = setup_test_db().await;
    let pk = CreateJob {
        name: "shared_job".to_string(),
        status: "ready".to_string(),
    }
    .insert::<Job>()
    .returning_pk(&pool)
    .await
    .unwrap();

    let mut conn1 = pool.get().await.unwrap();
    let tx1 = conn1.begin().await.unwrap();
    Job::select()
        .filter(Job::COLUMNS.id.eq(pk))
        .for_share()
        .one(&tx1)
        .await
        .unwrap();

    // Another FOR SHARE NOWAIT succeeds concurrently
    let mut conn2 = pool.get().await.unwrap();
    let tx2 = conn2.begin().await.unwrap();
    let shared = Job::select()
        .filter(Job::COLUMNS.id.eq(pk))
        .lock(RowLockStrength::Share, RowLockWait::NoWait)
        .one(&tx2)
        .await
        .unwrap();
    assert_eq!(shared.id, pk);

    // FOR UPDATE NOWAIT conflicts with FOR SHARE
    let mut conn3 = pool.get().await.unwrap();
    let tx3 = conn3.begin().await.unwrap();
    let err = Job::select()
        .filter(Job::COLUMNS.id.eq(pk))
        .for_update_nowait()
        .one(&tx3)
        .await
        .unwrap_err();
    assert!(is_lock_not_available(&err));

    tx3.rollback().await.unwrap();
    tx2.commit().await.unwrap();
    tx1.commit().await.unwrap();
}

#[tokio::test]
async fn test_for_key_share_compatible_with_for_no_key_update_and_blocks_for_update() {
    let pool = setup_test_db().await;
    let pk = CreateJob {
        name: "key_share_job".to_string(),
        status: "ready".to_string(),
    }
    .insert::<Job>()
    .returning_pk(&pool)
    .await
    .unwrap();

    let mut conn1 = pool.get().await.unwrap();
    let tx1 = conn1.begin().await.unwrap();
    Job::select()
        .filter(Job::COLUMNS.id.eq(pk))
        .for_key_share()
        .one(&tx1)
        .await
        .unwrap();

    // FOR NO KEY UPDATE NOWAIT is compatible with FOR KEY SHARE
    let mut conn2 = pool.get().await.unwrap();
    let tx2 = conn2.begin().await.unwrap();
    let row = Job::select()
        .filter(Job::COLUMNS.id.eq(pk))
        .lock(RowLockStrength::NoKeyUpdate, RowLockWait::NoWait)
        .one(&tx2)
        .await
        .unwrap();
    assert_eq!(row.id, pk);

    // FOR UPDATE NOWAIT conflicts with FOR KEY SHARE
    let mut conn3 = pool.get().await.unwrap();
    let tx3 = conn3.begin().await.unwrap();
    let err = Job::select()
        .filter(Job::COLUMNS.id.eq(pk))
        .for_update_nowait()
        .one(&tx3)
        .await
        .unwrap_err();
    assert!(is_lock_not_available(&err));

    tx3.rollback().await.unwrap();
    tx2.commit().await.unwrap();
    tx1.commit().await.unwrap();
}

// ============================================================================
// Transaction savepoint (nested transaction) tests
// ============================================================================

#[tokio::test]
async fn test_savepoint_commit_and_explicit_rollback() {
    let pool = setup_test_db().await;
    let mut conn = pool.get().await.unwrap();
    let mut tx = conn.begin().await.unwrap();

    CreateJob {
        name: "outer_job".to_string(),
        status: "ok".to_string(),
    }
    .insert::<Job>()
    .returning_pk(&tx)
    .await
    .unwrap();

    // Named savepoint that commits
    {
        let sp = tx.savepoint("sp_keep").await.unwrap();
        CreateJob {
            name: "kept_job".to_string(),
            status: "ok".to_string(),
        }
        .insert::<Job>()
        .returning_pk(&sp)
        .await
        .unwrap();
        sp.commit().await.unwrap();
    }

    // Named savepoint that rolls back
    {
        let sp = tx.savepoint("sp_discard").await.unwrap();
        CreateJob {
            name: "discarded_job".to_string(),
            status: "temp".to_string(),
        }
        .insert::<Job>()
        .returning_pk(&sp)
        .await
        .unwrap();
        sp.rollback().await.unwrap();
    }

    tx.commit().await.unwrap();

    let jobs = Job::select()
        .order_by(Job::COLUMNS.id)
        .all(&pool)
        .await
        .unwrap();
    let names: Vec<&str> = jobs.iter().map(|j| j.name.as_str()).collect();
    assert_eq!(names, vec!["outer_job", "kept_job"]);
}

#[tokio::test]
async fn test_savepoint_auto_rollback_on_drop() {
    let pool = setup_test_db().await;
    let mut conn = pool.get().await.unwrap();
    let mut tx = conn.begin().await.unwrap();

    CreateJob {
        name: "outer_kept".to_string(),
        status: "ok".to_string(),
    }
    .insert::<Job>()
    .returning_pk(&tx)
    .await
    .unwrap();

    // Auto-named nested transaction dropped without commit
    {
        let sp = tx.transaction().await.unwrap();
        CreateJob {
            name: "dropped_nested".to_string(),
            status: "temp".to_string(),
        }
        .insert::<Job>()
        .returning_pk(&sp)
        .await
        .unwrap();
        // drop(sp) without commit
    }

    tx.commit().await.unwrap();

    let jobs = Job::select().all(&pool).await.unwrap();
    assert_eq!(jobs.len(), 1);
    assert_eq!(jobs[0].name, "outer_kept");
}

#[tokio::test]
async fn test_savepoint_recovers_from_constraint_error_without_aborting_outer_tx() {
    let pool = setup_test_db().await;
    let mut conn = pool.get().await.unwrap();
    let mut tx = conn.begin().await.unwrap();

    CreateJob {
        name: "unique_name".to_string(),
        status: "ok".to_string(),
    }
    .insert::<Job>()
    .returning_pk(&tx)
    .await
    .unwrap();

    // Trigger a UNIQUE violation inside a savepoint and roll back only the savepoint
    {
        let sp = tx.savepoint("try_duplicate").await.unwrap();
        let dup_err = CreateJob {
            name: "unique_name".to_string(),
            status: "dup".to_string(),
        }
        .insert::<Job>()
        .returning_pk(&sp)
        .await
        .unwrap_err();
        assert!(matches!(
            dup_err,
            Error::Postgres(ref pg) if pg.code() == Some(&SqlState::UNIQUE_VIOLATION)
        ));
        sp.rollback().await.unwrap();
    }

    // Outer transaction remains healthy (not in 25P02 aborted state)
    CreateJob {
        name: "after_recovery".to_string(),
        status: "ok".to_string(),
    }
    .insert::<Job>()
    .returning_pk(&tx)
    .await
    .unwrap();

    tx.commit().await.unwrap();

    let jobs = Job::select()
        .order_by(Job::COLUMNS.id)
        .all(&pool)
        .await
        .unwrap();
    let names: Vec<&str> = jobs.iter().map(|j| j.name.as_str()).collect();
    assert_eq!(names, vec!["unique_name", "after_recovery"]);
}

#[tokio::test]
async fn test_nested_savepoints_and_outer_rollback() {
    let pool = setup_test_db().await;
    let mut conn = pool.get().await.unwrap();

    // Multi-level nesting: outer -> sp1 (commit) -> sp2 (rollback)
    {
        let mut tx = conn.begin().await.unwrap();
        CreateJob {
            name: "level_0".to_string(),
            status: "ok".to_string(),
        }
        .insert::<Job>()
        .returning_pk(&tx)
        .await
        .unwrap();

        {
            let mut sp1 = tx.savepoint("sp_level_1").await.unwrap();
            CreateJob {
                name: "level_1".to_string(),
                status: "ok".to_string(),
            }
            .insert::<Job>()
            .returning_pk(&sp1)
            .await
            .unwrap();

            {
                let sp2 = sp1.savepoint("sp_level_2").await.unwrap();
                CreateJob {
                    name: "level_2".to_string(),
                    status: "discarded".to_string(),
                }
                .insert::<Job>()
                .returning_pk(&sp2)
                .await
                .unwrap();
                sp2.rollback().await.unwrap();
            }

            sp1.commit().await.unwrap();
        }

        tx.commit().await.unwrap();
    }

    let jobs = Job::select()
        .order_by(Job::COLUMNS.id)
        .all(&pool)
        .await
        .unwrap();
    let names: Vec<&str> = jobs.iter().map(|j| j.name.as_str()).collect();
    assert_eq!(names, vec!["level_0", "level_1"]);

    // Rolling back outer transaction discards even committed savepoints
    {
        let mut tx = conn.begin().await.unwrap();
        {
            let sp = tx.transaction().await.unwrap();
            CreateJob {
                name: "rolled_back_by_outer".to_string(),
                status: "temp".to_string(),
            }
            .insert::<Job>()
            .returning_pk(&sp)
            .await
            .unwrap();
            sp.commit().await.unwrap();
        }
        tx.rollback().await.unwrap();
    }

    let jobs_after = Job::select()
        .order_by(Job::COLUMNS.id)
        .all(&pool)
        .await
        .unwrap();
    assert_eq!(jobs_after.len(), 2);
}
