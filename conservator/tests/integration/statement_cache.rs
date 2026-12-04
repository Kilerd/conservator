//! Integration tests for bounded LRU prepared statement caching, opt-out toggle,
//! bound LIMIT/OFFSET parameters, server-side statement cleanup, and DDL 0A000 recovery.

use conservator::{
    Creatable, DEFAULT_STATEMENT_CACHE_CAPACITY, Domain, Error, Executor, PooledConnection,
};
use deadpool_postgres::{Config, PoolConfig};
use std::sync::OnceLock;
use std::sync::atomic::{AtomicU32, Ordering};
use testcontainers::{Container, clients::Cli};
use testcontainers_modules::postgres::Postgres;
use tokio_postgres::SimpleQueryMessage;
use tokio_postgres::error::SqlState;

static DOCKER: OnceLock<Cli> = OnceLock::new();
static CONTAINER: OnceLock<Container<'static, Postgres>> = OnceLock::new();
static DB_COUNTER: AtomicU32 = AtomicU32::new(0);

fn get_container() -> &'static Container<'static, Postgres> {
    let docker = DOCKER.get_or_init(Cli::default);
    CONTAINER.get_or_init(|| docker.run(Postgres::default()))
}

#[derive(Debug, Domain)]
#[domain(table = "items")]
struct Item {
    #[domain(primary_key)]
    id: i32,
    name: String,
}

#[derive(Debug, Creatable)]
struct CreateItem {
    name: String,
}

async fn setup_test_db(cache_enabled: bool) -> PooledConnection {
    let container = get_container();
    let port = container.get_host_port_ipv4(5432);
    let db_num = DB_COUNTER.fetch_add(1, Ordering::SeqCst);
    let db_name = format!("stmt_cache_test_{}", db_num);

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
    test_config.pool = Some(PoolConfig {
        max_size: 1,
        ..Default::default()
    });
    let pool = PooledConnection::from_config(test_config)
        .unwrap()
        .with_statement_cache(cache_enabled);

    {
        let conn = pool.get().await.unwrap();
        conn.client()
            .batch_execute(
                "CREATE TABLE items (
                    id SERIAL PRIMARY KEY,
                    name TEXT NOT NULL
                )",
            )
            .await
            .unwrap();
    }

    pool
}

/// Inspect `pg_prepared_statements` using PostgreSQL's simple query protocol so the
/// inspection query itself never creates a prepared statement and flushes any pending
/// asynchronous `Close + Sync` messages queued by dropped `Statement` handles.
async fn server_prepared_statement_count(conn: &conservator::Connection) -> usize {
    let msgs = conn
        .client()
        .simple_query("SELECT COUNT(*) FROM pg_prepared_statements")
        .await
        .unwrap();
    for msg in msgs {
        if let SimpleQueryMessage::Row(row) = msg {
            return row.get(0).unwrap().parse::<usize>().unwrap();
        }
    }
    panic!("expected row from SELECT COUNT(*) FROM pg_prepared_statements");
}

async fn server_prepared_statement_sqls(conn: &conservator::Connection) -> Vec<String> {
    let msgs = conn
        .client()
        .simple_query("SELECT statement FROM pg_prepared_statements")
        .await
        .unwrap();
    let mut sqls = Vec::new();
    for msg in msgs {
        if let SimpleQueryMessage::Row(row) = msg {
            sqls.push(row.get(0).unwrap().to_string());
        }
    }
    sqls
}

async fn server_prepared_statement_name_for(
    conn: &conservator::Connection,
    sql_fragment: &str,
) -> Option<String> {
    let msgs = conn
        .client()
        .simple_query("SELECT name, statement FROM pg_prepared_statements")
        .await
        .unwrap();
    for msg in msgs {
        if let SimpleQueryMessage::Row(row) = msg {
            let name = row.get(0).unwrap();
            let stmt = row.get(1).unwrap();
            if stmt.contains(sql_fragment) {
                return Some(name.to_string());
            }
        }
    }
    None
}

#[tokio::test]
async fn test_statement_cache_enabled_by_default_reuses_and_clears_server_statements() {
    let pool = setup_test_db(true).await;
    assert!(pool.statement_cache_enabled());
    assert_eq!(
        pool.statement_cache_capacity(),
        DEFAULT_STATEMENT_CACHE_CAPACITY
    );

    let mut conn = pool.get().await.unwrap();
    assert!(conn.statement_cache_enabled());
    assert_eq!(conn.client().statement_cache.size(), 0);
    assert_eq!(server_prepared_statement_count(&conn).await, 0);

    // Execute the same query multiple times: cache should store it only once
    for i in 1..=3 {
        let pk = CreateItem {
            name: format!("item_{}", i),
        }
        .insert::<Item>()
        .returning_pk(&conn)
        .await
        .unwrap();
        assert_eq!(pk, i);
    }
    assert_eq!(conn.client().statement_cache.size(), 1);
    assert_eq!(server_prepared_statement_count(&conn).await, 1);

    // Execute a second distinct query multiple times
    for id in [1, 2, 3] {
        let item = Item::fetch_one_by_pk(&id, &conn).await.unwrap();
        assert_eq!(item.id, id);
    }
    assert_eq!(conn.client().statement_cache.size(), 2);

    // Inside a transaction, reusing an already-cached query must not grow the cache
    {
        let tx = conn.begin().await.unwrap();
        assert!(tx.statement_cache_enabled());
        let item = Item::fetch_one_by_pk(&1, &tx).await.unwrap();
        assert_eq!(item.name, "item_1");
        tx.commit().await.unwrap();
    }
    assert_eq!(conn.client().statement_cache.size(), 2);

    // A new query inside a transaction adds one cached entry
    {
        let tx = conn.begin().await.unwrap();
        let all = Item::select().all(&tx).await.unwrap();
        assert_eq!(all.len(), 3);
        tx.commit().await.unwrap();
    }
    assert_eq!(conn.client().statement_cache.size(), 3);
    assert_eq!(server_prepared_statement_count(&conn).await, 3);

    // Clearing the pool's statement cache resets BOTH client cache AND server-side statements
    pool.clear_statement_cache();
    assert_eq!(conn.client().statement_cache.size(), 0);
    assert_eq!(
        server_prepared_statement_count(&conn).await,
        0,
        "clear_statement_cache() must close all server-side prepared statements in PostgreSQL"
    );
}

#[tokio::test]
async fn test_statement_cache_lru_bounds_client_and_server_prepared_statements() {
    let pool = setup_test_db(true).await.with_statement_cache_capacity(5);
    assert_eq!(pool.statement_cache_capacity(), 5);

    // Seed rows so IN-list queries return real rows too
    for i in 1..=12 {
        CreateItem {
            name: format!("row_{i}"),
        }
        .insert::<Item>()
        .returning_pk(&pool)
        .await
        .unwrap();
    }

    // Clear after seeding so we measure only the bounded workload
    pool.clear_statement_cache();

    let conn = pool.get().await.unwrap();
    assert_eq!(conn.statement_cache_capacity(), 5);

    // Execute 40 distinct SQL queries (simulating dynamic/ad-hoc SQL and varying IN-list lengths)
    for n in 1..=30i32 {
        let sql = format!("SELECT $1::int4 + {n}");
        let val: i32 = conn.query_scalar(&sql, &[&10i32]).await.unwrap();
        assert_eq!(val, 10 + n);
        assert!(
            conn.client().statement_cache.size() <= 5,
            "client statement cache exceeded capacity 5 at iteration {n}"
        );
    }

    // Also run varying IN-list lengths (which produce distinct SQL templates)
    for len in 1..=10 {
        let ids: Vec<i32> = (1..=len).collect();
        let rows = Item::select()
            .filter(Item::COLUMNS.id.in_list(ids))
            .all(&conn)
            .await
            .unwrap();
        assert_eq!(rows.len(), len as usize);
        assert!(conn.client().statement_cache.size() <= 5);
    }

    assert_eq!(conn.client().statement_cache.size(), 5);
    assert_eq!(
        server_prepared_statement_count(&conn).await,
        5,
        "server-side pg_prepared_statements must not exceed LRU capacity"
    );

    // Return the single pooled connection (max_size = 1) before checking it out again below
    drop(conn);

    // Verify true LRU (not FIFO): clear, insert q1..=q3 into capacity 3, touch q1, insert q4 ->
    // q2 (least recently used) must be evicted and closed on PostgreSQL while q1 remains.
    pool.clear_statement_cache();
    let conn3 = pool.get().await.unwrap().with_statement_cache_capacity(3);
    assert_eq!(server_prepared_statement_count(&conn3).await, 0);

    let q1 = "SELECT 101 AS lru_probe_1";
    let q2 = "SELECT 102 AS lru_probe_2";
    let q3 = "SELECT 103 AS lru_probe_3";
    let q4 = "SELECT 104 AS lru_probe_4";

    let _: i32 = conn3.query_scalar(q1, &[]).await.unwrap();
    let _: i32 = conn3.query_scalar(q2, &[]).await.unwrap();
    let _: i32 = conn3.query_scalar(q3, &[]).await.unwrap();
    // Touch q1 so q2 becomes the oldest
    let _: i32 = conn3.query_scalar(q1, &[]).await.unwrap();
    // Insert q4 -> must evict q2
    let _: i32 = conn3.query_scalar(q4, &[]).await.unwrap();

    assert_eq!(conn3.client().statement_cache.size(), 3);
    let server_sqls = server_prepared_statement_sqls(&conn3).await;
    assert_eq!(server_sqls.len(), 3);
    assert!(
        server_sqls.iter().any(|s| s.contains("lru_probe_1")),
        "recently touched q1 must remain cached: {server_sqls:?}"
    );
    assert!(
        !server_sqls.iter().any(|s| s.contains("lru_probe_2")),
        "least-recently-used q2 must be evicted and closed on server: {server_sqls:?}"
    );
    assert!(
        server_sqls.iter().any(|s| s.contains("lru_probe_3")),
        "q3 must remain cached: {server_sqls:?}"
    );
    assert!(
        server_sqls.iter().any(|s| s.contains("lru_probe_4")),
        "newly prepared q4 must be cached: {server_sqls:?}"
    );
}

#[tokio::test]
async fn test_select_builder_pagination_limit_offset_reuses_single_prepared_statement() {
    let pool = setup_test_db(true).await;

    for i in 1..=25 {
        CreateItem {
            name: format!("page_item_{i:02}"),
        }
        .insert::<Item>()
        .returning_pk(&pool)
        .await
        .unwrap();
    }

    pool.clear_statement_cache();
    let conn = pool.get().await.unwrap();
    assert_eq!(server_prepared_statement_count(&conn).await, 0);

    let mut collected_ids = Vec::new();
    for page in 0..15 {
        let rows = Item::select()
            .order_by(Item::COLUMNS.id)
            .limit(2)
            .offset(page * 2)
            .all(&conn)
            .await
            .unwrap();
        collected_ids.extend(rows.into_iter().map(|item| item.id));
    }

    assert_eq!(collected_ids, (1..=25).collect::<Vec<i32>>());
    assert_eq!(
        conn.client().statement_cache.size(),
        1,
        "all paginated queries with different LIMIT/OFFSET must share 1 cached statement"
    );
    assert_eq!(server_prepared_statement_count(&conn).await, 1);
}

#[tokio::test]
async fn test_ddl_cached_plan_changed_retries_outside_tx_and_evicts_inside_tx() {
    let pool = setup_test_db(true).await;

    let pk = CreateItem {
        name: "ddl_row".to_string(),
    }
    .insert::<Item>()
    .returning_pk(&pool)
    .await
    .unwrap();
    pool.clear_statement_cache();

    let mut conn = pool.get().await.unwrap();
    let select_star = "SELECT * FROM items WHERE id = $1";

    // 1. Prime cache with SELECT * (2 columns: id, name). Drop the returned `Row` once
    //    inspected because `tokio_postgres::Row` holds an `Arc` to its `Statement` (delaying
    //    server-side `Close` until all `Row` clones referencing that statement are dropped).
    {
        let row_before = conn.query_one(select_star, &[&pk]).await.unwrap();
        assert_eq!(row_before.len(), 2);
    }
    assert_eq!(conn.client().statement_cache.size(), 1);

    // 2. Alter schema so cached SELECT * plan triggers SQLSTATE 0A000
    conn.client()
        .batch_execute("ALTER TABLE items ADD COLUMN extra TEXT NOT NULL DEFAULT 'v1'")
        .await
        .unwrap();

    // Outside a transaction, query_one automatically evicts the stale entry and retries once
    {
        let row_after = conn.query_one(select_star, &[&pk]).await.unwrap();
        assert_eq!(row_after.len(), 3);
        assert_eq!(row_after.get::<_, String>("extra"), "v1");
    }
    assert_eq!(conn.client().statement_cache.size(), 1);
    assert_eq!(server_prepared_statement_count(&conn).await, 1);

    // Verify query() and query_opt() outside a transaction also recover automatically
    conn.client()
        .batch_execute("ALTER TABLE items ADD COLUMN note TEXT NOT NULL DEFAULT 'n1'")
        .await
        .unwrap();
    {
        let rows_after = conn.query(select_star, &[&pk]).await.unwrap();
        assert_eq!(rows_after.len(), 1);
        assert_eq!(rows_after[0].len(), 4);
        assert_eq!(rows_after[0].get::<_, String>("note"), "n1");
    }

    conn.client()
        .batch_execute("ALTER TABLE items ADD COLUMN active BOOLEAN NOT NULL DEFAULT true")
        .await
        .unwrap();
    {
        let opt_after = conn.query_opt(select_star, &[&pk]).await.unwrap().unwrap();
        assert_eq!(opt_after.len(), 5);
        assert!(opt_after.get::<_, bool>("active"));
    }

    // 3. Inside a transaction: DDL makes cached SELECT * stale -> must evict and return 0A000
    //    error without retrying (transaction is aborted by PostgreSQL).
    conn.client()
        .batch_execute("ALTER TABLE items ADD COLUMN tag TEXT NOT NULL DEFAULT 't1'")
        .await
        .unwrap();

    {
        let tx = conn.begin().await.unwrap();
        let err = tx
            .query_one(select_star, &[&pk])
            .await
            .expect_err("cached plan change inside a transaction must return 0A000 error");
        match err {
            Error::Postgres(pg_err) => {
                let db_err = pg_err.as_db_error().expect("expected PostgreSQL DbError");
                assert_eq!(*db_err.code(), SqlState::FEATURE_NOT_SUPPORTED);
                assert_eq!(
                    db_err.routine(),
                    Some("RevalidateCachedQuery"),
                    "expected PostgreSQL RevalidateCachedQuery routine for locale-independent 0A000 check"
                );
                assert!(
                    db_err
                        .message()
                        .contains("cached plan must not change result type"),
                    "unexpected 0A000 message: {}",
                    db_err.message()
                );
            }
            other => panic!("expected Error::Postgres(0A000), got: {other:?}"),
        }
        tx.rollback().await.unwrap();
    }

    // The stale statement was evicted from both client cache and server when 0A000 occurred
    assert_eq!(conn.client().statement_cache.size(), 0);
    assert_eq!(server_prepared_statement_count(&conn).await, 0);

    // Subsequent transaction re-prepares cleanly with the updated 6-column schema
    {
        let tx = conn.begin().await.unwrap();
        let row = tx.query_one(select_star, &[&pk]).await.unwrap();
        assert_eq!(row.len(), 6);
        assert_eq!(row.get::<_, String>("tag"), "t1");
        tx.commit().await.unwrap();
    }
    assert_eq!(conn.client().statement_cache.size(), 1);
}

#[tokio::test]
async fn test_statement_cache_disabled_never_populates_cache_or_server_accumulation() {
    let pool = setup_test_db(false).await;
    assert!(!pool.statement_cache_enabled());

    let mut conn = pool.get().await.unwrap();
    assert!(!conn.statement_cache_enabled());

    // Exercise execute, query_one, query, query_opt, query_scalar on Connection
    let pk = CreateItem {
        name: "uncached_1".to_string(),
    }
    .insert::<Item>()
    .returning_pk(&conn)
    .await
    .unwrap();
    assert_eq!(pk, 1);

    let one = Item::fetch_one_by_pk(&pk, &conn).await.unwrap();
    assert_eq!(one.name, "uncached_1");

    let opt = Item::find_by_pk(&999, &conn).await.unwrap();
    assert!(opt.is_none());

    let all = Item::select().all(&conn).await.unwrap();
    assert_eq!(all.len(), 1);

    let count: i64 = conn
        .query_scalar("SELECT COUNT(*) FROM items", &[])
        .await
        .unwrap();
    assert_eq!(count, 1);

    let affected = Item::update()
        .set(Item::COLUMNS.name, "updated".to_string())
        .filter(Item::COLUMNS.id.eq(pk))
        .execute(&conn)
        .await
        .unwrap();
    assert_eq!(affected, 1);

    assert_eq!(conn.client().statement_cache.size(), 0);
    assert_eq!(server_prepared_statement_count(&conn).await, 0);

    // Exercise all Executor methods inside a Transaction and nested Savepoint with caching disabled
    {
        let mut tx = conn.begin().await.unwrap();
        assert!(!tx.statement_cache_enabled());

        let pk2 = CreateItem {
            name: "uncached_tx".to_string(),
        }
        .insert::<Item>()
        .returning_pk(&tx)
        .await
        .unwrap();
        let found = Item::find_by_pk(&pk2, &tx).await.unwrap();
        assert_eq!(found.as_ref().map(|i| i.name.as_str()), Some("uncached_tx"));

        {
            let sp = tx.savepoint("sp_uncached").await.unwrap();
            assert!(!sp.statement_cache_enabled());
            let sp_list = Item::select().all(&sp).await.unwrap();
            assert_eq!(sp_list.len(), 2);
            sp.commit().await.unwrap();
        }

        let tx_count: i64 = tx
            .query_scalar("SELECT COUNT(*) FROM items", &[])
            .await
            .unwrap();
        assert_eq!(tx_count, 2);

        let deleted = Item::delete()
            .filter(Item::COLUMNS.id.eq(pk2))
            .execute(&tx)
            .await
            .unwrap();
        assert_eq!(deleted, 1);

        tx.commit().await.unwrap();
    }

    assert_eq!(conn.client().statement_cache.size(), 0);
    assert_eq!(server_prepared_statement_count(&conn).await, 0);
}

#[tokio::test]
async fn test_connection_level_override_and_savepoint_inheritance() {
    let pool = setup_test_db(true).await.with_statement_cache_capacity(16);

    // Capacity 0 disables caching
    let conn_zero = pool.get().await.unwrap().with_statement_cache_capacity(0);
    let count: i64 = conn_zero
        .query_scalar("SELECT COUNT(*) FROM items", &[])
        .await
        .unwrap();
    assert_eq!(count, 0);
    assert_eq!(conn_zero.client().statement_cache.size(), 0);
    drop(conn_zero);

    // Connection toggle override disables caching
    let conn_off = pool.get().await.unwrap().with_statement_cache(false);
    assert!(!conn_off.statement_cache_enabled());
    let count2: i64 = conn_off
        .query_scalar("SELECT COUNT(*) FROM items", &[])
        .await
        .unwrap();
    assert_eq!(count2, 0);
    assert_eq!(conn_off.client().statement_cache.size(), 0);
    drop(conn_off);

    // Savepoint inherits enabled=true and capacity=16 from outer transaction
    let mut conn = pool.get().await.unwrap();
    {
        let mut tx = conn.begin().await.unwrap();
        assert!(tx.statement_cache_enabled());
        assert_eq!(tx.statement_cache_capacity(), 16);

        let sp = tx.savepoint("sp_cached").await.unwrap();
        assert!(sp.statement_cache_enabled());
        assert_eq!(sp.statement_cache_capacity(), 16);
        let _: i64 = sp
            .query_scalar("SELECT COUNT(*) FROM items", &[])
            .await
            .unwrap();
        sp.commit().await.unwrap();

        let auto_sp = tx.transaction().await.unwrap();
        assert!(auto_sp.statement_cache_enabled());
        assert_eq!(auto_sp.statement_cache_capacity(), 16);
        auto_sp.commit().await.unwrap();

        tx.commit().await.unwrap();
    }
    assert_eq!(conn.client().statement_cache.size(), 1);
}

#[tokio::test]
async fn test_deadpool_client_and_transaction_executor_use_prepare_cached() {
    let pool = setup_test_db(true).await;
    let mut raw_client = pool.pool().get().await.unwrap();
    assert_eq!(raw_client.statement_cache.size(), 0);

    // Repeated calls via Executor on deadpool_postgres::Client cache the statement once
    for _ in 0..3 {
        let rows = Executor::query(&raw_client, "SELECT id, name FROM items", &[])
            .await
            .unwrap();
        assert!(rows.is_empty());
    }
    assert_eq!(raw_client.statement_cache.size(), 1);

    // Calling via Executor on deadpool_postgres::Transaction reuses the same cache
    {
        let raw_tx = raw_client.transaction().await.unwrap();
        let rows = Executor::query(&raw_tx, "SELECT id, name FROM items", &[])
            .await
            .unwrap();
        assert!(rows.is_empty());

        let count: i64 = Executor::query_scalar(&raw_tx, "SELECT COUNT(*) FROM items", &[])
            .await
            .unwrap();
        assert_eq!(count, 0);
        raw_tx.commit().await.unwrap();
    }
    assert_eq!(raw_client.statement_cache.size(), 2);
}

#[tokio::test]
async fn test_lru_eviction_defers_server_close_while_row_holder_alive_then_closes_on_drop() {
    let pool = setup_test_db(true).await.with_statement_cache_capacity(2);
    let conn = pool.get().await.unwrap();

    // Execute q1 and hold the returned Row (which retains an Arc clone of q1's Statement)
    let held_row = conn
        .query_one("SELECT 101 AS concurrent_holder_q1", &[])
        .await
        .unwrap();

    // Execute q2 and q3 (dropping their results) to evict q1 from the capacity-2 LRU cache
    {
        let r2 = conn
            .query_one("SELECT 102 AS concurrent_holder_q2", &[])
            .await
            .unwrap();
        assert_eq!(r2.get::<_, i32>(0), 102);
    }
    {
        let r3 = conn
            .query_one("SELECT 103 AS concurrent_holder_q3", &[])
            .await
            .unwrap();
        assert_eq!(r3.get::<_, i32>(0), 103);
    }

    // Client cache evicted q1 down to capacity 2, while PostgreSQL keeps q1 open until
    // held_row drops (proving eviction does not prematurely close an in-use Statement).
    assert_eq!(conn.client().statement_cache.size(), 2);
    assert_eq!(held_row.get::<_, i32>(0), 101);
    let sqls_while_held = server_prepared_statement_sqls(&conn).await;
    assert!(
        sqls_while_held
            .iter()
            .any(|s| s.contains("concurrent_holder_q1")),
        "evicted statement must remain open while a Row still holds its clone: {sqls_while_held:?}"
    );
    assert_eq!(sqls_while_held.len(), 3);

    // Dropping the last holder immediately queues Close + Sync, removing q1 on the server
    drop(held_row);
    let sqls_after_drop = server_prepared_statement_sqls(&conn).await;
    assert_eq!(sqls_after_drop.len(), 2);
    assert!(
        !sqls_after_drop
            .iter()
            .any(|s| s.contains("concurrent_holder_q1")),
        "evicted statement must be closed on PostgreSQL once the last holder drops: {sqls_after_drop:?}"
    );
}

#[tokio::test]
async fn test_execute_insert_returning_star_0a000_retry_inserts_exactly_once() {
    let pool = setup_test_db(true).await;
    let conn = pool.get().await.unwrap();
    let insert_returning_star = "INSERT INTO items (name) VALUES ($1) RETURNING *";

    // Prime statement cache with INSERT ... RETURNING * (2 columns)
    let inserted_before = conn
        .execute(insert_returning_star, &[&"before_ddl"])
        .await
        .unwrap();
    assert_eq!(inserted_before, 1);
    assert_eq!(conn.client().statement_cache.size(), 1);
    let stmt_name_before = server_prepared_statement_name_for(&conn, "INSERT INTO items")
        .await
        .expect("INSERT ... RETURNING * should be prepared on PostgreSQL before DDL");

    // Run DDL so the cached INSERT ... RETURNING * plan hits SQLSTATE 0A000 at Bind time
    conn.client()
        .batch_execute("ALTER TABLE items ADD COLUMN extra TEXT NOT NULL DEFAULT 'v1'")
        .await
        .unwrap();

    // Connection::execute evicts stale plan and retries once; Bind failed before Execute on
    // the first attempt, so the row must be inserted EXACTLY once (no duplicate write).
    let inserted_after = conn
        .execute(insert_returning_star, &[&"after_ddl"])
        .await
        .unwrap();
    assert_eq!(inserted_after, 1);

    let stmt_name_after = server_prepared_statement_name_for(&conn, "INSERT INTO items")
        .await
        .expect("INSERT ... RETURNING * should be re-prepared on PostgreSQL after 0A000 retry");
    assert_ne!(
        stmt_name_before, stmt_name_after,
        "0A000 recovery must have evicted the stale statement ({stmt_name_before}) and prepared a new one"
    );

    let count_after: i64 = conn
        .query_scalar(
            "SELECT COUNT(*) FROM items WHERE name = $1",
            &[&"after_ddl"],
        )
        .await
        .unwrap();
    assert_eq!(
        count_after, 1,
        "0A000 retry on INSERT ... RETURNING * must not duplicate the write"
    );
}
