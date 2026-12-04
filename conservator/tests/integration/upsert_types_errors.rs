//! Integration tests for ON CONFLICT (DO NOTHING / DO UPDATE), InsertBuilder execute &
//! returning_*_optional, NaiveDate/NaiveTime/NaiveDateTime/Vec<Uuid>/Vec<bool>/Json<T>,
//! and Error SQLSTATE/constraint classification against real PostgreSQL.

use chrono::{NaiveDate, NaiveDateTime, NaiveTime};
use conservator::{
    ConflictTarget, Creatable, Domain, Error, Executor, Json, PooledConnection, SqlState, sql,
};
use deadpool_postgres::{Config, PoolConfig};
use serde::{Deserialize, Serialize};
use std::sync::OnceLock;
use std::sync::atomic::{AtomicU32, Ordering};
use testcontainers::{Container, clients::Cli};
use testcontainers_modules::postgres::Postgres;
use uuid::Uuid;

static DOCKER: OnceLock<Cli> = OnceLock::new();
static CONTAINER: OnceLock<Container<'static, Postgres>> = OnceLock::new();
static DB_COUNTER: AtomicU32 = AtomicU32::new(0);

fn get_container() -> &'static Container<'static, Postgres> {
    let docker = DOCKER.get_or_init(Cli::default);
    CONTAINER.get_or_init(|| docker.run(Postgres::default()))
}

async fn setup_test_db() -> (PooledConnection, u16) {
    let container = get_container();
    let port = container.get_host_port_ipv4(5432);
    let db_num = DB_COUNTER.fetch_add(1, Ordering::SeqCst);
    let db_name = format!("upsert_types_err_test_{}", db_num);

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
        max_size: 4,
        ..Default::default()
    });
    let pool = PooledConnection::from_config(test_config).unwrap();

    {
        let conn = pool.get().await.unwrap();
        conn.client()
            .batch_execute(
                r#"
                CREATE TABLE accounts (
                    id SERIAL PRIMARY KEY,
                    email TEXT NOT NULL,
                    name TEXT NOT NULL,
                    score INT NOT NULL DEFAULT 0,
                    idempotency_key TEXT,
                    CONSTRAINT uq_accounts_email UNIQUE (email),
                    CONSTRAINT chk_accounts_score_non_negative CHECK (score >= 0)
                );

                CREATE UNIQUE INDEX uq_accounts_idempotency_key
                    ON accounts (idempotency_key)
                    WHERE idempotency_key IS NOT NULL;

                CREATE TABLE orders (
                    id SERIAL PRIMARY KEY,
                    account_id INT NOT NULL,
                    label TEXT NOT NULL,
                    CONSTRAINT fk_orders_account FOREIGN KEY (account_id) REFERENCES accounts (id)
                );

                CREATE TABLE typed_records (
                    id SERIAL PRIMARY KEY,
                    event_date DATE NOT NULL,
                    event_time TIME NOT NULL,
                    event_ts TIMESTAMP NOT NULL,
                    related_ids UUID[] NOT NULL,
                    flags BOOL[] NOT NULL,
                    metadata JSONB NOT NULL,
                    raw_json JSON NOT NULL,
                    opt_date DATE,
                    opt_metadata JSONB
                );
                "#,
            )
            .await
            .unwrap();
    }

    (pool, port)
}

#[derive(Debug, Clone, PartialEq, Eq, Domain)]
#[domain(table = "accounts")]
struct Account {
    #[domain(primary_key)]
    id: i32,
    email: String,
    name: String,
    score: i32,
    idempotency_key: Option<String>,
}

#[derive(Debug, Clone, Creatable)]
struct CreateAccount {
    email: String,
    name: String,
    score: i32,
    idempotency_key: Option<String>,
}

#[derive(Debug, Clone, Creatable)]
struct PartialCreateAccount {
    email: String,
    name: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct RecordMetadata {
    version: u32,
    tags: Vec<String>,
    enabled: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Domain)]
#[domain(table = "typed_records")]
struct TypedRecord {
    #[domain(primary_key)]
    id: i32,
    event_date: NaiveDate,
    event_time: NaiveTime,
    event_ts: NaiveDateTime,
    related_ids: Vec<Uuid>,
    flags: Vec<bool>,
    metadata: Json<RecordMetadata>,
    raw_json: Json<RecordMetadata>,
    opt_date: Option<NaiveDate>,
    opt_metadata: Option<Json<RecordMetadata>>,
}

#[derive(Debug, Clone, Creatable)]
struct CreateTypedRecord {
    event_date: NaiveDate,
    event_time: NaiveTime,
    event_ts: NaiveDateTime,
    related_ids: Vec<Uuid>,
    flags: Vec<bool>,
    metadata: Json<RecordMetadata>,
    raw_json: Json<RecordMetadata>,
    opt_date: Option<NaiveDate>,
    opt_metadata: Option<Json<RecordMetadata>>,
}

#[sql(scalar)]
async fn fetch_record_metadata(id: i32) -> Json<RecordMetadata> {
    "SELECT metadata FROM typed_records WHERE id = :id"
}

#[sql(scalar)]
async fn find_record_opt_metadata(id: i32) -> Option<Json<RecordMetadata>> {
    "SELECT opt_metadata FROM typed_records WHERE id = :id"
}

#[sql(execute)]
async fn update_record_metadata(id: i32, meta: Json<RecordMetadata>) -> u64 {
    "UPDATE typed_records SET metadata = :meta WHERE id = :id"
}

#[tokio::test]
async fn test_insert_builder_execute_and_on_conflict_do_nothing_inside_transaction() {
    let (pool, _) = setup_test_db().await;

    // 1. InsertBuilder::execute() returns affected row count (1 on insert, 0 on conflict skip)
    let inserted = CreateAccount {
        email: "alice@example.com".to_string(),
        name: "Alice".to_string(),
        score: 10,
        idempotency_key: Some("idem-1".to_string()),
    }
    .insert::<Account>()
    .execute(&pool)
    .await
    .unwrap();
    assert_eq!(inserted, 1);

    let skipped_any = CreateAccount {
        email: "alice@example.com".to_string(),
        name: "Alice Duplicate".to_string(),
        score: 99,
        idempotency_key: Some("idem-2".to_string()),
    }
    .insert::<Account>()
    .on_conflict_do_nothing(ConflictTarget::Any)
    .execute(&pool)
    .await
    .unwrap();
    assert_eq!(skipped_any, 0);

    // 2. Inside a Transaction, ON CONFLICT DO NOTHING + returning_*_optional must return Ok(None)
    //    without putting PostgreSQL into 25P02 aborted-transaction state.
    let mut conn = pool.get().await.unwrap();
    let tx = conn.begin().await.unwrap();

    // Column target conflict -> returning_pk_optional returns None
    let conflict_pk = CreateAccount {
        email: "alice@example.com".to_string(),
        name: "Should Skip".to_string(),
        score: 50,
        idempotency_key: None,
    }
    .insert::<Account>()
    .on_conflict_do_nothing(ConflictTarget::columns(["email"]))
    .returning_pk_optional(&tx)
    .await
    .unwrap();
    assert_eq!(conflict_pk, None);

    // Partial unique index target conflict -> returning_entity_optional returns None
    let conflict_partial = CreateAccount {
        email: "different@example.com".to_string(),
        name: "Duplicate Idem".to_string(),
        score: 20,
        idempotency_key: Some("idem-1".to_string()),
    }
    .insert::<Account>()
    .on_conflict_do_nothing(ConflictTarget::columns_where(
        ["idempotency_key"],
        "idempotency_key IS NOT NULL",
    ))
    .returning_entity_optional(&tx)
    .await
    .unwrap();
    assert_eq!(conflict_partial, None);

    // Named constraint target conflict -> returning_entity_optional returns None
    let conflict_constraint = CreateAccount {
        email: "alice@example.com".to_string(),
        name: "Duplicate Constraint".to_string(),
        score: 30,
        idempotency_key: None,
    }
    .insert::<Account>()
    .on_conflict_do_nothing(ConflictTarget::constraint("uq_accounts_email"))
    .returning_entity_optional(&tx)
    .await
    .unwrap();
    assert_eq!(conflict_constraint, None);

    // Transaction is still healthy! Two rows with NULL idempotency_key both insert cleanly
    // because the partial unique index filters `WHERE idempotency_key IS NOT NULL`.
    let bob = CreateAccount {
        email: "bob@example.com".to_string(),
        name: "Bob".to_string(),
        score: 15,
        idempotency_key: None,
    }
    .insert::<Account>()
    .on_conflict_do_nothing(ConflictTarget::columns_where(
        ["idempotency_key"],
        "idempotency_key IS NOT NULL",
    ))
    .returning_entity_optional(&tx)
    .await
    .unwrap()
    .expect("new row with NULL idempotency_key should insert");
    assert_eq!(bob.email, "bob@example.com");

    let carol_pk = CreateAccount {
        email: "carol@example.com".to_string(),
        name: "Carol".to_string(),
        score: 25,
        idempotency_key: None,
    }
    .insert::<Account>()
    .on_conflict_do_nothing(ConflictTarget::columns_where(
        ["idempotency_key"],
        "idempotency_key IS NOT NULL",
    ))
    .returning_pk_optional(&tx)
    .await
    .unwrap()
    .expect("second row with NULL idempotency_key should also insert");
    assert!(carol_pk > bob.id);

    tx.commit().await.unwrap();

    let all = Account::fetch_all(&pool).await.unwrap();
    assert_eq!(all.len(), 3);
}

#[tokio::test]
async fn test_insert_builder_on_conflict_do_update_all_targets() {
    let (pool, _) = setup_test_db().await;

    let original = CreateAccount {
        email: "upsert@example.com".to_string(),
        name: "Initial".to_string(),
        score: 10,
        idempotency_key: Some("k-100".to_string()),
    }
    .insert::<Account>()
    .returning_entity(&pool)
    .await
    .unwrap();

    // 1. Column target DO UPDATE: updates `name` and `score`, preserves `id` and `idempotency_key`
    let after_col_upsert = CreateAccount {
        email: "upsert@example.com".to_string(),
        name: "Updated By Column".to_string(),
        score: 42,
        idempotency_key: Some("ignored-key".to_string()),
    }
    .insert::<Account>()
    .on_conflict_do_update(ConflictTarget::columns(["email"]), ["name", "score"])
    .returning_entity(&pool)
    .await
    .unwrap();
    assert_eq!(after_col_upsert.id, original.id);
    assert_eq!(after_col_upsert.name, "Updated By Column");
    assert_eq!(after_col_upsert.score, 42);
    assert_eq!(after_col_upsert.idempotency_key.as_deref(), Some("k-100"));

    // 2. Partial unique index target DO UPDATE
    let after_partial_upsert = CreateAccount {
        email: "unused@example.com".to_string(),
        name: "Updated By Partial Index".to_string(),
        score: 999,
        idempotency_key: Some("k-100".to_string()),
    }
    .insert::<Account>()
    .on_conflict_do_update(
        ConflictTarget::columns_where(["idempotency_key"], "idempotency_key IS NOT NULL"),
        ["name"],
    )
    .returning_entity_optional(&pool)
    .await
    .unwrap()
    .expect("DO UPDATE returns the updated row");
    assert_eq!(after_partial_upsert.id, original.id);
    assert_eq!(after_partial_upsert.name, "Updated By Partial Index");
    assert_eq!(after_partial_upsert.score, 42); // untouched

    // 3. Named constraint target DO UPDATE via returning_pk_optional
    let updated_pk = CreateAccount {
        email: "upsert@example.com".to_string(),
        name: "Updated By Constraint".to_string(),
        score: 77,
        idempotency_key: None,
    }
    .insert::<Account>()
    .on_conflict_do_update(ConflictTarget::constraint("uq_accounts_email"), ["score"])
    .returning_pk_optional(&pool)
    .await
    .unwrap();
    assert_eq!(updated_pk, Some(original.id));

    let fetched = Account::fetch_one_by_pk(&original.id, &pool).await.unwrap();
    assert_eq!(fetched.name, "Updated By Partial Index");
    assert_eq!(fetched.score, 77);

    // 4. Invalid DO UPDATE with ConflictTarget::Any fails fast before executing SQL
    let invalid_err = CreateAccount {
        email: "x@example.com".to_string(),
        name: "X".to_string(),
        score: 1,
        idempotency_key: None,
    }
    .insert::<Account>()
    .on_conflict_do_update(ConflictTarget::Any, ["name"])
    .execute(&pool)
    .await
    .unwrap_err();
    assert!(matches!(invalid_err, Error::InvalidQuery(_)));

    // 5. Invalid DO UPDATE referencing a column omitted from the Creatable struct fails fast
    //    with Error::InvalidQuery so EXCLUDED cannot overwrite existing data with defaults/NULL
    let omitted_col_err = PartialCreateAccount {
        email: "upsert@example.com".to_string(),
        name: "Partial".to_string(),
    }
    .insert::<Account>()
    .on_conflict_do_update(ConflictTarget::columns(["email"]), ["score"])
    .execute(&pool)
    .await
    .unwrap_err();
    assert!(matches!(omitted_col_err, Error::InvalidQuery(_)));

    let untouched = Account::fetch_one_by_pk(&original.id, &pool).await.unwrap();
    assert_eq!(untouched.score, 77);
}

#[tokio::test]
async fn test_insert_many_builder_on_conflict_do_nothing_and_do_update() {
    let (pool, _) = setup_test_db().await;

    let seed = CreateAccount {
        email: "a@example.com".to_string(),
        name: "Alpha".to_string(),
        score: 1,
        idempotency_key: None,
    }
    .insert::<Account>()
    .returning_entity(&pool)
    .await
    .unwrap();

    // Batch DO NOTHING: 1 duplicate skipped, 2 new rows inserted
    let inserted_pks = Account::insert_many(vec![
        CreateAccount {
            email: "a@example.com".to_string(),
            name: "Alpha Dup".to_string(),
            score: 99,
            idempotency_key: None,
        },
        CreateAccount {
            email: "b@example.com".to_string(),
            name: "Beta".to_string(),
            score: 2,
            idempotency_key: None,
        },
        CreateAccount {
            email: "c@example.com".to_string(),
            name: "Gamma".to_string(),
            score: 3,
            idempotency_key: None,
        },
    ])
    .on_conflict_do_nothing(ConflictTarget::columns(["email"]))
    .returning_pk(&pool)
    .await
    .unwrap();
    assert_eq!(inserted_pks.len(), 2);

    // Seed row untouched
    let seed_after = Account::fetch_one_by_pk(&seed.id, &pool).await.unwrap();
    assert_eq!(seed_after.name, "Alpha");
    assert_eq!(seed_after.score, 1);

    // Batch DO UPDATE: updates Alpha & Beta, inserts Delta
    let upserted = Account::insert_many(vec![
        CreateAccount {
            email: "a@example.com".to_string(),
            name: "Alpha v2".to_string(),
            score: 10,
            idempotency_key: None,
        },
        CreateAccount {
            email: "b@example.com".to_string(),
            name: "Beta v2".to_string(),
            score: 20,
            idempotency_key: None,
        },
        CreateAccount {
            email: "d@example.com".to_string(),
            name: "Delta".to_string(),
            score: 40,
            idempotency_key: None,
        },
    ])
    .on_conflict_do_update(ConflictTarget::columns(["email"]), ["name", "score"])
    .returning_entity(&pool)
    .await
    .unwrap();
    assert_eq!(upserted.len(), 3);
    let alpha = upserted
        .iter()
        .find(|a| a.email == "a@example.com")
        .expect("a@example.com should be in RETURNING rows");
    assert_eq!(alpha.id, seed.id);
    assert_eq!(alpha.name, "Alpha v2");
    assert_eq!(alpha.score, 10);
    let beta = upserted
        .iter()
        .find(|a| a.email == "b@example.com")
        .expect("b@example.com should be in RETURNING rows");
    assert_eq!(beta.name, "Beta v2");
    assert_eq!(beta.score, 20);
    let delta = upserted
        .iter()
        .find(|a| a.email == "d@example.com")
        .expect("d@example.com should be in RETURNING rows");
    assert_eq!(delta.name, "Delta");
    assert_eq!(delta.score, 40);

    // Duplicate conflict keys within the same DO UPDATE batch fail with PostgreSQL SQLSTATE 21000
    // (`CARDINALITY_VIOLATION`: "ON CONFLICT DO UPDATE command cannot affect row a second time").
    let dup_batch_err = Account::insert_many(vec![
        CreateAccount {
            email: "dup-in-batch@example.com".to_string(),
            name: "First".to_string(),
            score: 1,
            idempotency_key: None,
        },
        CreateAccount {
            email: "dup-in-batch@example.com".to_string(),
            name: "Second".to_string(),
            score: 2,
            idempotency_key: None,
        },
    ])
    .on_conflict_do_update(ConflictTarget::columns(["email"]), ["name", "score"])
    .execute(&pool)
    .await
    .unwrap_err();
    assert_eq!(
        dup_batch_err.sql_state(),
        Some(&SqlState::CARDINALITY_VIOLATION)
    );
}

#[tokio::test]
async fn test_naive_chrono_arrays_and_typed_json_roundtrip() {
    let (pool, _) = setup_test_db().await;

    let date = NaiveDate::from_ymd_opt(2026, 6, 15).unwrap();
    let time = NaiveTime::from_hms_micro_opt(9, 45, 30, 123_456).unwrap();
    let ts = NaiveDateTime::new(date, time);
    let uuids = vec![Uuid::new_v4(), Uuid::new_v4()];
    let flags = vec![true, false, true];
    let meta = RecordMetadata {
        version: 1,
        tags: vec!["rust".to_string(), "postgres".to_string()],
        enabled: true,
    };
    let raw_meta = RecordMetadata {
        version: 2,
        tags: vec!["json-col".to_string()],
        enabled: false,
    };

    let inserted = CreateTypedRecord {
        event_date: date,
        event_time: time,
        event_ts: ts,
        related_ids: uuids.clone(),
        flags: flags.clone(),
        metadata: Json(meta.clone()),
        raw_json: Json(raw_meta.clone()),
        opt_date: Some(date),
        opt_metadata: None,
    }
    .insert::<TypedRecord>()
    .returning_entity(&pool)
    .await
    .unwrap();

    assert_eq!(inserted.event_date, date);
    assert_eq!(inserted.event_time, time);
    assert_eq!(inserted.event_ts, ts);
    assert_eq!(inserted.related_ids, uuids);
    assert_eq!(inserted.flags, flags);
    assert_eq!(inserted.metadata, Json(meta.clone()));
    assert_eq!(inserted.raw_json, Json(raw_meta.clone()));
    assert_eq!(inserted.opt_date, Some(date));
    assert_eq!(inserted.opt_metadata, None);

    // Filter with NaiveDate, Vec<Uuid>, Vec<bool>, and Json<T> in SelectBuilder
    let mut found = TypedRecord::select()
        .filter(
            TypedRecord::COLUMNS.event_date.eq(date)
                & TypedRecord::COLUMNS.related_ids.eq(uuids.clone())
                & TypedRecord::COLUMNS.flags.eq(flags.clone())
                & TypedRecord::COLUMNS.metadata.eq(Json(meta.clone())),
        )
        .one(&pool)
        .await
        .unwrap();
    assert_eq!(found, inserted);

    // Active Record save() with NaiveDate, Vec<Uuid>, Vec<bool>, and Json<T>
    let saved_date = NaiveDate::from_ymd_opt(2026, 6, 20).unwrap();
    found.event_date = saved_date;
    found.flags = vec![false, true];
    found.save(&pool).await.unwrap();
    let reloaded = TypedRecord::fetch_one_by_pk(&found.id, &pool)
        .await
        .unwrap();
    assert_eq!(reloaded.event_date, saved_date);
    assert_eq!(reloaded.flags, vec![false, true]);

    // UpdateBuilder::set with NaiveDate, Vec<Uuid>, and Option<Json<T>>
    let next_date = NaiveDate::from_ymd_opt(2026, 7, 1).unwrap();
    let opt_meta = RecordMetadata {
        version: 3,
        tags: vec!["optional".to_string()],
        enabled: true,
    };
    let updated_rows = TypedRecord::update()
        .set(TypedRecord::COLUMNS.opt_date, Some(next_date))
        .set(
            TypedRecord::COLUMNS.opt_metadata,
            Some(Json(opt_meta.clone())),
        )
        .filter(TypedRecord::COLUMNS.id.eq(inserted.id))
        .execute(&pool)
        .await
        .unwrap();
    assert_eq!(updated_rows, 1);

    // #[sql(scalar)] and #[sql(execute)] with Json<T> and Option<Json<T>> directly
    assert_eq!(
        fetch_record_metadata(inserted.id, &pool).await.unwrap(),
        Json(meta)
    );
    assert_eq!(
        find_record_opt_metadata(inserted.id, &pool).await.unwrap(),
        Some(Json(opt_meta.clone()))
    );

    let updated_meta = RecordMetadata {
        version: 4,
        tags: vec!["via-sql-macro".to_string()],
        enabled: false,
    };
    assert_eq!(
        update_record_metadata(inserted.id, Json(updated_meta.clone()), &pool)
            .await
            .unwrap(),
        1
    );
    assert_eq!(
        fetch_record_metadata(inserted.id, &pool).await.unwrap(),
        Json(updated_meta)
    );

    // SQL NULL in opt_metadata decodes cleanly to None via #[sql(scalar)] -> Option<Json<T>>
    let null_id = CreateTypedRecord {
        event_date: date,
        event_time: time,
        event_ts: ts,
        related_ids: vec![],
        flags: vec![],
        metadata: Json(raw_meta.clone()),
        raw_json: Json(raw_meta),
        opt_date: None,
        opt_metadata: None,
    }
    .insert::<TypedRecord>()
    .returning_pk(&pool)
    .await
    .unwrap();
    assert_eq!(
        find_record_opt_metadata(null_id, &pool).await.unwrap(),
        None
    );

    // Mismatched JSONB payload returns Err cleanly (no panic)
    pool.execute(
        "UPDATE typed_records SET metadata = '{\"unexpected\": true}'::jsonb WHERE id = $1",
        &[&null_id],
    )
    .await
    .unwrap();
    let decode_err = fetch_record_metadata(null_id, &pool).await.unwrap_err();
    assert!(matches!(decode_err, Error::Postgres(_)));
}

#[tokio::test]
async fn test_error_sql_state_and_constraint_classification() {
    let (pool, port) = setup_test_db().await;

    let acc_id = CreateAccount {
        email: "unique@example.com".to_string(),
        name: "Owner".to_string(),
        score: 5,
        idempotency_key: None,
    }
    .insert::<Account>()
    .returning_pk(&pool)
    .await
    .unwrap();
    assert!(acc_id > 0);

    // 1. Unique constraint violation (23505)
    let unique_err = CreateAccount {
        email: "unique@example.com".to_string(),
        name: "Dup".to_string(),
        score: 5,
        idempotency_key: None,
    }
    .insert::<Account>()
    .execute(&pool)
    .await
    .unwrap_err();
    assert_eq!(unique_err.sql_state(), Some(&SqlState::UNIQUE_VIOLATION));
    assert_eq!(unique_err.constraint_name(), Some("uq_accounts_email"));
    assert!(unique_err.is_unique_violation());
    assert!(!unique_err.is_foreign_key_violation());
    assert!(!unique_err.is_check_violation());

    // 2. Foreign key constraint violation (23503)
    let fk_err = pool
        .execute(
            "INSERT INTO orders (account_id, label) VALUES ($1, $2)",
            &[&999_999i32, &"orphan"],
        )
        .await
        .unwrap_err();
    assert_eq!(fk_err.sql_state(), Some(&SqlState::FOREIGN_KEY_VIOLATION));
    assert_eq!(fk_err.constraint_name(), Some("fk_orders_account"));
    assert!(fk_err.is_foreign_key_violation());
    assert!(!fk_err.is_unique_violation());
    assert!(!fk_err.is_check_violation());

    // 3. CHECK constraint violation (23514)
    let check_err = CreateAccount {
        email: "negative@example.com".to_string(),
        name: "Bad Score".to_string(),
        score: -10,
        idempotency_key: None,
    }
    .insert::<Account>()
    .execute(&pool)
    .await
    .unwrap_err();
    assert_eq!(check_err.sql_state(), Some(&SqlState::CHECK_VIOLATION));
    assert_eq!(
        check_err.constraint_name(),
        Some("chk_accounts_score_non_negative")
    );
    assert!(check_err.is_check_violation());
    assert!(!check_err.is_unique_violation());
    assert!(!check_err.is_foreign_key_violation());

    // 4. Other PostgreSQL constraint error (23502 NOT NULL) does not match any of the 3 helpers
    let not_null_err = pool
        .execute(
            "INSERT INTO accounts (email, name) VALUES (NULL, 'NoEmail')",
            &[],
        )
        .await
        .unwrap_err();
    assert_eq!(
        not_null_err.sql_state(),
        Some(&SqlState::NOT_NULL_VIOLATION)
    );
    assert!(!not_null_err.is_unique_violation());
    assert!(!not_null_err.is_foreign_key_violation());
    assert!(!not_null_err.is_check_violation());

    // 5. PoolError::Backend(pg_err) also exposes sql_state() (e.g. 3D000 invalid_catalog_name)
    let mut bad_db_cfg = Config::new();
    bad_db_cfg.host = Some("127.0.0.1".to_string());
    bad_db_cfg.port = Some(port);
    bad_db_cfg.user = Some("postgres".to_string());
    bad_db_cfg.password = Some("postgres".to_string());
    bad_db_cfg.dbname = Some("definitely_missing_db_12345".to_string());
    let bad_pool = PooledConnection::from_config(bad_db_cfg).unwrap();
    let pool_err = bad_pool.get().await.unwrap_err();
    assert_eq!(pool_err.sql_state(), Some(&SqlState::INVALID_CATALOG_NAME));
    assert_eq!(pool_err.constraint_name(), None);
}
