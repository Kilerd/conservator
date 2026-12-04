//! Integration tests for dynamic query expressions (`ilike`, `ilike_escaped`, `in_list([])`,
//! `eq_any`, `Expression::raw`, `tuple2`/`tuple3`), `SelectBuilder::count`/`exists`,
//! `UpdateBuilder::set_if_some`/`set_raw`, `UPDATE`/`DELETE ... RETURNING`, and
//! `InsertBuilder::set_raw` against real PostgreSQL.

use chrono::{DateTime, TimeZone, Utc};
use conservator::{
    ConflictTarget, Creatable, Domain, Error, Executor, Expression, IntoValue, PooledConnection,
    escape_like_pattern, tuple2, tuple3,
};
use deadpool_postgres::{Config, PoolConfig};
use serde_json::json;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicU32, Ordering};
use testcontainers::{Container, clients::Cli};
use testcontainers_modules::postgres::Postgres;

static DOCKER: OnceLock<Cli> = OnceLock::new();
static CONTAINER: OnceLock<Container<'static, Postgres>> = OnceLock::new();
static DB_COUNTER: AtomicU32 = AtomicU32::new(0);

fn get_container() -> &'static Container<'static, Postgres> {
    let docker = DOCKER.get_or_init(Cli::default);
    CONTAINER.get_or_init(|| docker.run(Postgres::default()))
}

async fn setup_test_db() -> PooledConnection {
    let container = get_container();
    let port = container.get_host_port_ipv4(5432);
    let db_num = DB_COUNTER.fetch_add(1, Ordering::SeqCst);
    let db_name = format!("dyn_query_p1b_test_{}", db_num);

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
                CREATE TABLE tasks (
                    id SERIAL PRIMARY KEY,
                    tenant_id INT NOT NULL,
                    title TEXT NOT NULL,
                    description TEXT,
                    priority INT NOT NULL DEFAULT 1,
                    attempts INT NOT NULL DEFAULT 0,
                    spec JSONB NOT NULL DEFAULT '{}'::jsonb,
                    updated_at TIMESTAMPTZ NOT NULL DEFAULT now(),
                    CONSTRAINT uq_tasks_tenant_title UNIQUE (tenant_id, title)
                );

                CREATE TABLE task_labels (
                    id SERIAL PRIMARY KEY,
                    task_id INT NOT NULL REFERENCES tasks(id) ON DELETE CASCADE,
                    label TEXT NOT NULL
                );
                "#,
            )
            .await
            .unwrap();
    }

    pool
}

#[derive(Debug, Clone, PartialEq, Domain)]
#[domain(table = "tasks")]
struct Task {
    #[domain(primary_key)]
    id: i32,
    tenant_id: i32,
    title: String,
    description: Option<String>,
    priority: i32,
    attempts: i32,
    spec: serde_json::Value,
    updated_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Creatable)]
struct CreateTask {
    tenant_id: i32,
    title: String,
    description: Option<String>,
    priority: i32,
    spec: serde_json::Value,
    updated_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Creatable)]
struct CreateTaskMinimal {
    tenant_id: i32,
    title: String,
    priority: i32,
}

#[tokio::test]
async fn test_ilike_ilike_escaped_in_list_empty_and_eq_any() {
    let pool = setup_test_db().await;
    let base_ts = Utc.with_ymd_and_hms(2026, 5, 1, 12, 0, 0).unwrap();

    let rows_to_insert = vec![
        CreateTask {
            tenant_id: 1,
            title: r"Save 100%_real\path".to_string(),
            description: Some("Special OFFER 50%_off".to_string()),
            priority: 1,
            spec: json!({"tier": "pro"}),
            updated_at: base_ts,
        },
        CreateTask {
            tenant_id: 1,
            title: r"Save 1000Xreal\path".to_string(),
            description: Some("Regular offer 500Xoff".to_string()),
            priority: 2,
            spec: json!({"tier": "free"}),
            updated_at: base_ts,
        },
        CreateTask {
            tenant_id: 2,
            title: "Alpha Beta".to_string(),
            description: None,
            priority: 3,
            spec: json!({"tier": "pro"}),
            updated_at: base_ts,
        },
    ];
    let inserted = Task::insert_many(rows_to_insert)
        .returning_entity(&pool)
        .await
        .unwrap();

    // 1. Case-insensitive ilike on Field<String>
    let alpha = Task::select()
        .filter(Task::COLUMNS.title.ilike("alpha%"))
        .all(&pool)
        .await
        .unwrap();
    assert_eq!(alpha.len(), 1);
    assert_eq!(alpha[0].id, inserted[2].id);

    // 2. ilike_escaped on Field<String>: literal `%`, `_`, `\` must NOT act as wildcards
    let pat = format!("%{}%", escape_like_pattern(r"100%_REAL\", '\\'));
    let literal_match = Task::select()
        .filter(Task::COLUMNS.title.ilike_escaped(&pat, '\\'))
        .all(&pool)
        .await
        .unwrap();
    assert_eq!(literal_match.len(), 1);
    assert_eq!(literal_match[0].id, inserted[0].id);

    // 3. ilike_contains on Field<Option<String>>
    let opt_match = Task::select()
        .filter(Task::COLUMNS.description.ilike_contains("50%_OFF"))
        .all(&pool)
        .await
        .unwrap();
    assert_eq!(opt_match.len(), 1);
    assert_eq!(opt_match[0].id, inserted[0].id);

    // 4. in_list(vec![]) generates valid FALSE predicate (never syntax-error `IN ()`)
    let empty_in = Task::select()
        .filter(Task::COLUMNS.id.in_list(vec![]))
        .all(&pool)
        .await
        .unwrap();
    assert!(empty_in.is_empty());

    let or_empty_in = Task::select()
        .filter(Task::COLUMNS.id.in_list(vec![]) | Task::COLUMNS.priority.eq(3))
        .all(&pool)
        .await
        .unwrap();
    assert_eq!(or_empty_in.len(), 1);
    assert_eq!(or_empty_in[0].id, inserted[2].id);

    // 5. eq_any generates `= ANY($n)` (non-empty and empty Vec)
    let any_rows = Task::select()
        .filter(
            Task::COLUMNS
                .id
                .eq_any(vec![inserted[0].id, inserted[2].id]),
        )
        .order_by(Task::COLUMNS.id.asc())
        .all(&pool)
        .await
        .unwrap();
    assert_eq!(any_rows.len(), 2);
    assert_eq!(any_rows[0].id, inserted[0].id);
    assert_eq!(any_rows[1].id, inserted[2].id);

    let any_empty = Task::select()
        .filter(Task::COLUMNS.id.eq_any(Vec::<i32>::new()))
        .all(&pool)
        .await
        .unwrap();
    assert!(any_empty.is_empty());
}

#[tokio::test]
async fn test_expression_raw_exists_jsonb_tuple_cursors_count_and_exists() {
    let pool = setup_test_db().await;
    let t1 = Utc.with_ymd_and_hms(2026, 5, 1, 10, 0, 0).unwrap();
    let t2 = Utc.with_ymd_and_hms(2026, 5, 1, 11, 0, 0).unwrap();

    // Four tasks where two share the exact same updated_at (`t2`) to exercise tuple tie-breaking
    let tasks = Task::insert_many(vec![
        CreateTask {
            tenant_id: 1,
            title: "t1-a".to_string(),
            description: None,
            priority: 1,
            spec: json!({"archived": false, "kind": "doc"}),
            updated_at: t1,
        },
        CreateTask {
            tenant_id: 1,
            title: "t2-b".to_string(),
            description: None,
            priority: 2,
            spec: json!({"archived": false, "kind": "img"}),
            updated_at: t2,
        },
        CreateTask {
            tenant_id: 1,
            title: "t2-c".to_string(),
            description: None,
            priority: 2,
            spec: json!({"archived": true, "kind": "img"}),
            updated_at: t2,
        },
        CreateTask {
            tenant_id: 2,
            title: "other-tenant".to_string(),
            description: None,
            priority: 5,
            spec: json!({"archived": false, "kind": "doc"}),
            updated_at: t2,
        },
    ])
    .returning_entity(&pool)
    .await
    .unwrap();

    // Attach label 'urgent' to tasks[0] and tasks[2]
    pool.execute(
        "INSERT INTO task_labels (task_id, label) VALUES ($1, 'urgent'), ($2, 'urgent')",
        &[&tasks[0].id, &tasks[2].id],
    )
    .await
    .unwrap();

    // 1. Expression::raw with EXISTS subquery + JSONB predicate + `'{}'::jsonb` literal
    //    Combined with tenant_id filter, verifying parameter renumbering AND outer-paren precedence.
    let raw_filtered = Task::select()
        .filter(Task::COLUMNS.tenant_id.eq(1))
        .filter(Expression::raw(
            "\"spec\" @> '{}'::jsonb AND \"spec\"->>'archived' IS DISTINCT FROM {}",
            vec!["true".to_string().into_value()],
        ))
        .filter(Expression::raw(
            "EXISTS (SELECT 1 FROM task_labels l WHERE l.task_id = tasks.\"id\" AND l.label = $1)",
            vec!["urgent".to_string().into_value()],
        ))
        .all(&pool)
        .await
        .unwrap();
    assert_eq!(raw_filtered.len(), 1);
    assert_eq!(raw_filtered[0].id, tasks[0].id);

    // 2. Expression::raw outer-paren precedence protects tenant filter even with raw `OR`
    let tenant_safe = Task::select()
        .filter(Task::COLUMNS.tenant_id.eq(1))
        .filter(Expression::raw(
            "\"priority\" = $1 OR \"priority\" = $2",
            vec![1i32.into_value(), 5i32.into_value()],
        ))
        .all(&pool)
        .await
        .unwrap();
    assert_eq!(tenant_safe.len(), 1);
    assert_eq!(tenant_safe[0].tenant_id, 1);

    // 2b. Unbalanced parentheses in Expression::raw are rejected before execution so tenant
    //     filters cannot be bypassed, while `--` and `)` inside string / dollar-quoted literals
    //     are allowed and execute cleanly against PostgreSQL.
    let paren_attack = Task::select()
        .filter(Task::COLUMNS.tenant_id.eq(1))
        .filter(Expression::raw(
            "\"priority\" = {}) OR (true",
            vec![1i32.into_value()],
        ))
        .all(&pool)
        .await
        .unwrap_err();
    assert!(matches!(paren_attack, Error::InvalidQuery(_)));

    let literal_dashes_and_parens = Task::select()
        .filter(Task::COLUMNS.tenant_id.eq(1))
        .filter(Expression::raw(
            "\"title\" != '-- )' AND \"title\" != $$-- (not a comment)$$ AND \"priority\" = {}",
            vec![1i32.into_value()],
        ))
        .all(&pool)
        .await
        .unwrap();
    assert_eq!(literal_dashes_and_parens.len(), 1);
    assert_eq!(literal_dashes_and_parens[0].id, tasks[0].id);

    // 3. Tuple2 keyset cursor pagination (ORDER BY updated_at DESC, id DESC) across ties
    let page1 = Task::select()
        .filter(Task::COLUMNS.tenant_id.eq(1))
        .order_by(Task::COLUMNS.updated_at.desc())
        .order_by(Task::COLUMNS.id.desc())
        .limit(1)
        .all(&pool)
        .await
        .unwrap();
    assert_eq!(page1.len(), 1);
    assert_eq!(page1[0].id, tasks[2].id);

    let page2 = Task::select()
        .filter(Task::COLUMNS.tenant_id.eq(1))
        .filter(
            tuple2(Task::COLUMNS.updated_at, Task::COLUMNS.id)
                .lt((page1[0].updated_at, page1[0].id)),
        )
        .order_by(Task::COLUMNS.updated_at.desc())
        .order_by(Task::COLUMNS.id.desc())
        .limit(2)
        .all(&pool)
        .await
        .unwrap();
    assert_eq!(page2.len(), 2);
    assert_eq!(page2[0].id, tasks[1].id); // Same timestamp `t2`, smaller id
    assert_eq!(page2[1].id, tasks[0].id); // Earlier timestamp `t1`

    // Tuple3 ASC cursor comparison
    let gt_rows = Task::select()
        .filter(Task::COLUMNS.tenant_id.eq(1))
        .filter(
            tuple3(
                Task::COLUMNS.priority,
                Task::COLUMNS.updated_at,
                Task::COLUMNS.id,
            )
            .gt((1, t1, tasks[0].id)),
        )
        .order_by(Task::COLUMNS.id.asc())
        .all(&pool)
        .await
        .unwrap();
    assert_eq!(gt_rows.len(), 2);
    assert_eq!(gt_rows[0].id, tasks[1].id);
    assert_eq!(gt_rows[1].id, tasks[2].id);

    // 4. SelectBuilder::count() and SelectBuilder::exists()
    let total_t1 = Task::select()
        .filter(Task::COLUMNS.tenant_id.eq(1))
        .order_by(Task::COLUMNS.id.desc())
        .limit(1) // ignored by count()
        .count(&pool)
        .await
        .unwrap();
    assert_eq!(total_t1, 3);

    // count() with DISTINCT ON / GROUP BY counts distinct groups cleanly
    let distinct_priorities = Task::select()
        .distinct_on(Task::COLUMNS.priority)
        .filter(Task::COLUMNS.tenant_id.eq(1))
        .count(&pool)
        .await
        .unwrap();
    assert_eq!(distinct_priorities, 2); // priority 1 and priority 2

    let grouped_count = Task::select()
        .filter(Task::COLUMNS.tenant_id.eq(1))
        .group_by(Task::COLUMNS.id)
        .count(&pool)
        .await
        .unwrap();
    assert_eq!(grouped_count, 3);

    assert!(
        Task::select()
            .filter(Task::COLUMNS.tenant_id.eq(1))
            .exists(&pool)
            .await
            .unwrap()
    );
    assert!(
        !Task::select()
            .filter(Task::COLUMNS.tenant_id.eq(999))
            .exists(&pool)
            .await
            .unwrap()
    );
    assert_eq!(
        Task::select()
            .filter(Task::COLUMNS.tenant_id.eq(999))
            .count(&pool)
            .await
            .unwrap(),
        0
    );
}

#[tokio::test]
async fn test_update_set_if_some_set_raw_and_update_delete_returning() {
    let pool = setup_test_db().await;
    let old_ts = Utc.with_ymd_and_hms(2020, 1, 1, 0, 0, 0).unwrap();

    let tasks = Task::insert_many(vec![
        CreateTask {
            tenant_id: 1,
            title: "job-1".to_string(),
            description: Some("initial desc".to_string()),
            priority: 1,
            spec: json!({"a": 1}),
            updated_at: old_ts,
        },
        CreateTask {
            tenant_id: 1,
            title: "job-2".to_string(),
            description: Some("keep me".to_string()),
            priority: 1,
            spec: json!({"a": 2}),
            updated_at: old_ts,
        },
    ])
    .returning_entity(&pool)
    .await
    .unwrap();

    // 1. set_if_some (Some updates, None skips; Option<Option<T>> sets NULL) + set_raw ("attempts" + 1, now(), JSONB ||)
    //    + returning_optional inside a Transaction (required by TransactionalExecutor)
    let patch_title: Option<String> = Some("job-1-patched".to_string());
    let patch_priority: Option<i32> = None; // skipped
    let patch_desc: Option<Option<String>> = Some(None); // explicitly set NULL

    let updated = {
        let mut conn = pool.get().await.unwrap();
        let tx = conn.begin().await.unwrap();
        let row = Task::update()
            .set_raw(Task::COLUMNS.updated_at, "now()", vec![])
            .set_raw(Task::COLUMNS.attempts, "\"attempts\" + 1", vec![])
            .set_raw(
                Task::COLUMNS.spec,
                "\"spec\" || {}",
                vec![json!({"patched": true}).into_value()],
            )
            .set_if_some(Task::COLUMNS.title, patch_title)
            .set_if_some(Task::COLUMNS.priority, patch_priority)
            .set_if_some(Task::COLUMNS.description, patch_desc)
            .filter(Task::COLUMNS.id.eq(tasks[0].id))
            .returning_optional(&tx)
            .await
            .unwrap()
            .expect("expected 1 updated row");
        tx.commit().await.unwrap();
        row
    };

    assert_eq!(updated.id, tasks[0].id);
    assert_eq!(updated.title, "job-1-patched");
    assert_eq!(updated.priority, 1); // unchanged
    assert_eq!(updated.description, None); // cleared to NULL
    assert_eq!(updated.attempts, 1);
    assert_eq!(updated.spec, json!({"a": 1, "patched": true}));
    assert!(updated.updated_at > old_ts);

    // 1b. Line-comment attack in UpdateBuilder::set_raw with a parameterless filter is rejected
    //     before hitting PostgreSQL, leaving rows untouched.
    let comment_attack_err = Task::update()
        .set_raw(Task::COLUMNS.updated_at, "now() -- x", vec![])
        .filter(Task::COLUMNS.description.is_null())
        .execute(&pool)
        .await
        .unwrap_err();
    assert!(matches!(comment_attack_err, Error::InvalidQuery(_)));
    let job2_untouched = Task::fetch_one_by_pk(&tasks[1].id, &pool).await.unwrap();
    assert_eq!(job2_untouched.updated_at, old_ts);

    // 2. Update returning_optional inside a transaction:
    //    - 0 matching rows -> Ok(None)
    //    - 2 matching rows -> Err(Error::TooManyRows(2)); rolling back leaves rows unmodified.
    {
        let mut conn = pool.get().await.unwrap();
        let tx = conn.begin().await.unwrap();
        let updated_none = Task::update()
            .set_raw(Task::COLUMNS.attempts, "\"attempts\" + 1", vec![])
            .filter(Task::COLUMNS.id.eq(999_999))
            .returning_optional(&tx)
            .await
            .unwrap();
        assert_eq!(updated_none, None);

        let err_multi_update = Task::update()
            .set_raw(Task::COLUMNS.attempts, "\"attempts\" + 1", vec![])
            .filter(Task::COLUMNS.tenant_id.eq(1))
            .returning_optional(&tx)
            .await
            .unwrap_err();
        assert!(matches!(err_multi_update, Error::TooManyRows(2)));
        tx.rollback().await.unwrap();
    }
    // Verify rollback undid the multi-row update completely
    assert_eq!(
        Task::fetch_one_by_pk(&tasks[0].id, &pool)
            .await
            .unwrap()
            .attempts,
        1
    );
    assert_eq!(
        Task::fetch_one_by_pk(&tasks[1].id, &pool)
            .await
            .unwrap()
            .attempts,
        0
    );

    // 3. Update returning_all updates and returns all matching rows outside a transaction
    let updated_all = Task::update()
        .set_raw(
            Task::COLUMNS.attempts,
            "\"attempts\" + $1",
            vec![5i32.into_value()],
        )
        .filter(Task::COLUMNS.tenant_id.eq(1))
        .returning_all(&pool)
        .await
        .unwrap();
    assert_eq!(updated_all.len(), 2);
    assert!(updated_all.iter().all(|t| t.attempts >= 5));

    // 4. Delete returning_optional inside a transaction (0 -> None, 1 -> Some) and returning_all
    {
        let mut conn = pool.get().await.unwrap();
        let tx = conn.begin().await.unwrap();
        let deleted_none = Task::delete()
            .filter(Task::COLUMNS.id.eq(999_999))
            .returning_optional(&tx)
            .await
            .unwrap();
        assert_eq!(deleted_none, None);

        let deleted_one = Task::delete()
            .filter(Task::COLUMNS.id.eq(tasks[0].id))
            .returning_optional(&tx)
            .await
            .unwrap()
            .expect("expected deleted task");
        assert_eq!(deleted_one.id, tasks[0].id);
        tx.commit().await.unwrap();
    }

    // Insert one more so 2 rows remain, then test Delete returning_all
    let extra = CreateTask {
        tenant_id: 1,
        title: "job-3".to_string(),
        description: None,
        priority: 9,
        spec: json!({}),
        updated_at: old_ts,
    }
    .insert::<Task>()
    .returning_entity(&pool)
    .await
    .unwrap();
    assert_eq!(extra.priority, 9);

    let deleted_all = Task::delete()
        .filter(Task::COLUMNS.tenant_id.eq(1))
        .returning_all(&pool)
        .await
        .unwrap();
    assert_eq!(deleted_all.len(), 2);
    assert_eq!(Task::select().count(&pool).await.unwrap(), 0);
}

#[tokio::test]
async fn test_insert_builder_set_raw_expressions_and_override() {
    let pool = setup_test_db().await;
    let before = Utc::now() - chrono::Duration::seconds(5);

    // 1. Append SQL expressions for columns omitted from Creatable (now() + parameterized CASE)
    let inserted = CreateTaskMinimal {
        tenant_id: 7,
        title: "expr-insert".to_string(),
        priority: 1,
    }
    .insert::<Task>()
    .set_raw(Task::COLUMNS.updated_at, "now()", vec![])
    .set_raw(
        Task::COLUMNS.description,
        "CASE WHEN {} >= 10 THEN {} ELSE 'normal' END",
        vec![15i32.into_value(), "high-priority".to_string().into_value()],
    )
    .set_raw(
        Task::COLUMNS.spec,
        "jsonb_build_object('source', $1::text)",
        vec!["builder".to_string().into_value()],
    )
    .returning_entity(&pool)
    .await
    .unwrap();

    assert_eq!(inserted.tenant_id, 7);
    assert_eq!(inserted.title, "expr-insert");
    assert_eq!(inserted.priority, 1);
    assert_eq!(inserted.description.as_deref(), Some("high-priority"));
    assert_eq!(inserted.spec, json!({"source": "builder"}));
    assert!(inserted.updated_at >= before);

    // 2. Override a column ALREADY present in Creatable (`priority`) with a parameterized CASE
    //    expression without duplicating the column in INSERT (...)
    let overridden_pk = CreateTaskMinimal {
        tenant_id: 7,
        title: "override-insert".to_string(),
        priority: 0, // overridden below
    }
    .insert::<Task>()
    .set_raw(
        Task::COLUMNS.priority,
        "CASE WHEN $1 THEN $2 ELSE 1 END",
        vec![true.into_value(), 99i32.into_value()],
    )
    .set_raw(Task::COLUMNS.updated_at, "now()", vec![])
    .returning_pk(&pool)
    .await
    .unwrap();

    let overridden = Task::fetch_one_by_pk(&overridden_pk, &pool).await.unwrap();
    assert_eq!(overridden.priority, 99);
    assert_eq!(overridden.title, "override-insert");

    // 3. Invalid raw placeholder fails fast with Error::InvalidQuery
    let err = CreateTaskMinimal {
        tenant_id: 7,
        title: "bad".to_string(),
        priority: 1,
    }
    .insert::<Task>()
    .set_raw(
        Task::COLUMNS.description,
        "CASE WHEN {} THEN {} END",
        vec![],
    )
    .returning_pk(&pool)
    .await
    .unwrap_err();
    assert!(matches!(err, Error::InvalidQuery(_)));

    // 4. set_raw + on_conflict_do_nothing inside a transaction returns Ok(None) on conflict
    //    without putting PostgreSQL into 25P02 aborted-transaction state.
    {
        let mut conn = pool.get().await.unwrap();
        let tx = conn.begin().await.unwrap();
        let skipped = CreateTaskMinimal {
            tenant_id: 7,
            title: "expr-insert".to_string(), // conflicts with row inserted in step 1
            priority: 42,
        }
        .insert::<Task>()
        .set_raw(Task::COLUMNS.updated_at, "now()", vec![])
        .on_conflict_do_nothing(ConflictTarget::columns(["tenant_id", "title"]))
        .returning_entity_optional(&tx)
        .await
        .unwrap();
        assert_eq!(skipped, None);

        // Transaction is still healthy (not 25P02): subsequent query on &tx succeeds
        let count_in_tx = Task::select()
            .filter(Task::COLUMNS.tenant_id.eq(7))
            .count(&tx)
            .await
            .unwrap();
        assert_eq!(count_in_tx, 2);
        tx.commit().await.unwrap();
    }

    // 5. set_raw + on_conflict_do_update: column appended via set_raw (`updated_at = now()`)
    //    is recognized as part of the effective INSERT column list so EXCLUDED."updated_at"
    //    refreshes the timestamp on conflict.
    let old_ts = Utc.with_ymd_and_hms(2020, 1, 1, 0, 0, 0).unwrap();
    let seeded = CreateTask {
        tenant_id: 7,
        title: "upsert-raw-ts".to_string(),
        description: Some("seed".to_string()),
        priority: 1,
        spec: json!({}),
        updated_at: old_ts,
    }
    .insert::<Task>()
    .returning_entity(&pool)
    .await
    .unwrap();
    assert_eq!(seeded.updated_at, old_ts);

    let upserted = CreateTaskMinimal {
        tenant_id: 7,
        title: "upsert-raw-ts".to_string(),
        priority: 88,
    }
    .insert::<Task>()
    .set_raw(Task::COLUMNS.updated_at, "now()", vec![])
    .on_conflict_do_update(
        ConflictTarget::columns(["tenant_id", "title"]),
        ["priority", "updated_at"],
    )
    .returning_entity(&pool)
    .await
    .unwrap();
    assert_eq!(upserted.id, seeded.id);
    assert_eq!(upserted.priority, 88);
    assert!(upserted.updated_at > old_ts);
}
