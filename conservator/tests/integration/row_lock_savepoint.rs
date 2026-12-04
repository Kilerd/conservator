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

#[derive(Debug, Clone, Domain)]
#[domain(table = "projects")]
struct Project {
    #[domain(primary_key)]
    project_id: i32,
    project_name: String,
}

#[derive(Debug, Creatable)]
struct CreateProject {
    project_name: String,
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
            "CREATE TABLE projects (
                project_id SERIAL PRIMARY KEY,
                project_name TEXT NOT NULL
            );
            CREATE TABLE jobs (
                id SERIAL PRIMARY KEY,
                name TEXT NOT NULL UNIQUE,
                status TEXT NOT NULL
            );",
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

#[tokio::test]
async fn test_for_update_wait_blocks_until_lock_timeout() {
    let pool = setup_test_db().await;
    let pk = CreateJob {
        name: "blocking_job".to_string(),
        status: "pending".to_string(),
    }
    .insert::<Job>()
    .returning_pk(&pool)
    .await
    .unwrap();

    let mut conn1 = pool.get().await.unwrap();
    let tx1 = conn1.begin().await.unwrap();
    Job::select()
        .filter(Job::COLUMNS.id.eq(pk))
        .for_update()
        .one(&tx1)
        .await
        .unwrap();

    // Default RowLockWait::Wait blocks until lock_timeout expires (55P03)
    let mut conn2 = pool.get().await.unwrap();
    let tx2 = conn2.begin().await.unwrap();
    tx2.execute("SET LOCAL lock_timeout = '100ms'", &[])
        .await
        .unwrap();
    let err = Job::select()
        .filter(Job::COLUMNS.id.eq(pk))
        .for_update()
        .one(&tx2)
        .await
        .unwrap_err();
    assert!(
        is_lock_not_available(&err),
        "expected LOCK_NOT_AVAILABLE (55P03) after lock_timeout, got: {:?}",
        err
    );

    tx2.rollback().await.unwrap();
    tx1.commit().await.unwrap();
}

#[tokio::test]
async fn test_row_lock_with_join_defaults_to_primary_table_only_and_skip_locked_does_not_overskip()
{
    let pool = setup_test_db().await;
    let project_id = CreateProject {
        project_name: "shared_project".to_string(),
    }
    .insert::<Project>()
    .returning_pk(&pool)
    .await
    .unwrap();
    let job1_id = CreateJob {
        name: "joined_job_1".to_string(),
        status: "pending".to_string(),
    }
    .insert::<Job>()
    .returning_pk(&pool)
    .await
    .unwrap();
    let job2_id = CreateJob {
        name: "joined_job_2".to_string(),
        status: "pending".to_string(),
    }
    .insert::<Job>()
    .returning_pk(&pool)
    .await
    .unwrap();

    // Worker 1 locks job1 with INNER JOIN projects; default OF jobs locks ONLY jobs, not projects
    let mut conn1 = pool.get().await.unwrap();
    let tx1 = conn1.begin().await.unwrap();
    let claimed1 = Job::select()
        .join("projects", Project::COLUMNS.project_id.eq(project_id))
        .order_by(Job::COLUMNS.id)
        .limit(1)
        .for_update_skip_locked()
        .one(&tx1)
        .await
        .unwrap();
    assert_eq!(claimed1.id, job1_id);

    // Concurrent transaction can still lock the joined projects row (proves projects was NOT locked)
    let mut conn2 = pool.get().await.unwrap();
    {
        let tx_proj = conn2.begin().await.unwrap();
        let proj = Project::select()
            .filter(Project::COLUMNS.project_id.eq(project_id))
            .for_update_nowait()
            .one(&tx_proj)
            .await
            .unwrap();
        assert_eq!(proj.project_id, project_id);
        assert_eq!(proj.project_name, "shared_project");
        tx_proj.rollback().await.unwrap();
    }

    // Worker 2 running the same joined SKIP LOCKED query must NOT falsely skip job2
    let tx2 = conn2.begin().await.unwrap();
    let claimed2 = Job::select()
        .join("projects", Project::COLUMNS.project_id.eq(project_id))
        .order_by(Job::COLUMNS.id)
        .limit(1)
        .for_update_skip_locked()
        .one(&tx2)
        .await
        .unwrap();
    assert_eq!(claimed2.id, job2_id);

    // Job 1 itself IS locked
    let mut conn3 = pool.get().await.unwrap();
    {
        let tx3 = conn3.begin().await.unwrap();
        let err = Job::select()
            .filter(Job::COLUMNS.id.eq(job1_id))
            .for_update_nowait()
            .one(&tx3)
            .await
            .unwrap_err();
        assert!(is_lock_not_available(&err));
        tx3.rollback().await.unwrap();
    }

    tx2.commit().await.unwrap();
    tx1.commit().await.unwrap();

    // Explicit lock_of(["jobs", "projects"]) DOES lock both tables
    let tx_both = conn1.begin().await.unwrap();
    Job::select()
        .join("projects", Project::COLUMNS.project_id.eq(project_id))
        .filter(Job::COLUMNS.id.eq(job1_id))
        .lock_of(
            RowLockStrength::Update,
            RowLockWait::Wait,
            ["jobs", "projects"],
        )
        .one(&tx_both)
        .await
        .unwrap();

    let tx_check_proj = conn2.begin().await.unwrap();
    let proj_err = Project::select()
        .filter(Project::COLUMNS.project_id.eq(project_id))
        .for_update_nowait()
        .one(&tx_check_proj)
        .await
        .unwrap_err();
    assert!(
        is_lock_not_available(&proj_err),
        "explicit lock_of([jobs, projects]) must lock projects too, got: {:?}",
        proj_err
    );
    tx_check_proj.rollback().await.unwrap();
    tx_both.commit().await.unwrap();

    // LEFT JOIN with default OF jobs locks the non-nullable left table cleanly
    let tx_left = conn1.begin().await.unwrap();
    let left_rows = Job::select()
        .left_join("projects", Project::COLUMNS.project_id.eq(99999))
        .order_by(Job::COLUMNS.id)
        .for_update()
        .all(&tx_left)
        .await
        .unwrap();
    assert_eq!(left_rows.len(), 2);

    // Invalid combinations are rejected before hitting PostgreSQL
    let invalid_left_target = Job::select()
        .left_join("projects", Project::COLUMNS.project_id.eq(project_id))
        .for_update_of(["projects"])
        .all(&tx_left)
        .await
        .unwrap_err();
    assert!(matches!(invalid_left_target, Error::InvalidQuery(_)));

    let invalid_distinct = Job::select()
        .distinct()
        .for_update()
        .all(&tx_left)
        .await
        .unwrap_err();
    assert!(matches!(invalid_distinct, Error::InvalidQuery(_)));

    tx_left.commit().await.unwrap();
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

#[tokio::test]
async fn test_savepoint_special_characters_and_sql_injection_safety() {
    let pool = setup_test_db().await;

    CreateJob {
        name: "baseline".to_string(),
        status: "ok".to_string(),
    }
    .insert::<Job>()
    .returning_pk(&pool)
    .await
    .unwrap();

    let mut conn = pool.get().await.unwrap();
    let mut tx = conn.begin().await.unwrap();

    // Empty and NUL-byte names are rejected before executing SQL
    assert!(matches!(
        tx.savepoint("").await,
        Err(Error::InvalidQuery(_))
    ));
    assert!(matches!(
        tx.savepoint("bad\0sp").await,
        Err(Error::InvalidQuery(_))
    ));

    // Names containing SQL injection payloads, quotes, semicolons, spaces, keywords, and Unicode
    let special_names = [
        "sp; DROP TABLE jobs; --",
        "weird \"quote\"; DELETE FROM jobs; --",
        "step 1 with spaces",
        "select order from",
        "保存点_中文 1; DROP TABLE jobs",
    ];

    // 1. Commit path for each special name
    for (idx, name) in special_names.iter().enumerate() {
        let sp = tx.savepoint(*name).await.unwrap();
        CreateJob {
            name: format!("committed_{}", idx),
            status: "ok".to_string(),
        }
        .insert::<Job>()
        .returning_pk(&sp)
        .await
        .unwrap();
        sp.commit().await.unwrap();
    }

    // 2. Explicit rollback path for each special name
    for (idx, name) in special_names.iter().enumerate() {
        let sp = tx.savepoint(*name).await.unwrap();
        CreateJob {
            name: format!("rolled_back_{}", idx),
            status: "temp".to_string(),
        }
        .insert::<Job>()
        .returning_pk(&sp)
        .await
        .unwrap();
        sp.rollback().await.unwrap();
    }

    // 3. Auto-rollback on Drop path for special names (including semicolon + quotes + Unicode)
    for (idx, name) in special_names.iter().enumerate() {
        let sp = tx.savepoint(*name).await.unwrap();
        CreateJob {
            name: format!("dropped_{}", idx),
            status: "temp".to_string(),
        }
        .insert::<Job>()
        .returning_pk(&sp)
        .await
        .unwrap();
        // drop(sp) executes ROLLBACK TO "<escaped>"
    }

    tx.commit().await.unwrap();

    // Table must still exist and contain only baseline + the 5 committed rows
    let all_jobs = Job::select()
        .order_by(Job::COLUMNS.id)
        .all(&pool)
        .await
        .unwrap();
    let names: Vec<&str> = all_jobs.iter().map(|j| j.name.as_str()).collect();
    assert_eq!(
        names,
        vec![
            "baseline",
            "committed_0",
            "committed_1",
            "committed_2",
            "committed_3",
            "committed_4",
        ]
    );
}
