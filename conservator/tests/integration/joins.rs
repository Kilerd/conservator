//! Integration tests for `SelectBuilder` JOIN enhancements:
//! - `Field::eq_col` / `ne_col` / `gt_col` / `lt_col` (including nullable FK vs non-null PK)
//! - Multi-column `ON` predicates (column comparisons combined with bound filters)
//! - Automatic table qualification in `SELECT`, `WHERE`, `ON`, `GROUP BY`, `ORDER BY`,
//!   `DISTINCT ON`, `count()`, and `exists()` when JOINs or table aliases are present
//! - Table aliases (`SelectBuilder::alias`, `join_as`, `left_join_as`, `join_table_as`,
//!   `left_join_table_as`, `<Entity>::COLUMNS.aliased(...)`, reserved-keyword aliases,
//!   and self-joins)
//! - Selecting joined table columns via `select_column` / `select_column_as` / `select_columns`
//!   + `returning::<Dto>()`
//! - Row-level locking (`for_update` / `for_update_of`) with aliased tables and outer joins

use chrono::{DateTime, TimeZone, Utc};
use conservator::{
    Creatable, Domain, Error, Executor, PooledConnection, SelectColumn, Selectable, tuple2,
};
use deadpool_postgres::{Config, PoolConfig};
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
    let db_name = format!("joins_p1c_test_{}", db_num);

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
                CREATE TABLE users (
                    id SERIAL PRIMARY KEY,
                    tenant_id INT NOT NULL,
                    name TEXT NOT NULL,
                    email TEXT,
                    created_at TIMESTAMPTZ NOT NULL
                );

                CREATE TABLE orders (
                    id SERIAL PRIMARY KEY,
                    tenant_id INT NOT NULL,
                    user_id INT NOT NULL REFERENCES users(id) ON DELETE CASCADE,
                    status TEXT NOT NULL,
                    total INT NOT NULL,
                    created_at TIMESTAMPTZ NOT NULL
                );

                CREATE TABLE categories (
                    id SERIAL PRIMARY KEY,
                    tenant_id INT NOT NULL,
                    name TEXT NOT NULL,
                    parent_id INT REFERENCES categories(id) ON DELETE SET NULL
                );
                "#,
            )
            .await
            .unwrap();
    }

    pool
}

#[derive(Debug, Clone, Domain)]
#[domain(table = "users")]
struct User {
    #[domain(primary_key)]
    id: i32,
    tenant_id: i32,
    name: String,
    email: Option<String>,
    created_at: DateTime<Utc>,
}

#[derive(Debug, Creatable)]
struct CreateUser {
    tenant_id: i32,
    name: String,
    email: Option<String>,
    created_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Domain)]
#[domain(table = "orders")]
struct Order {
    #[domain(primary_key)]
    id: i32,
    tenant_id: i32,
    user_id: i32,
    status: String,
    total: i32,
    created_at: DateTime<Utc>,
}

#[derive(Debug, Creatable)]
struct CreateOrder {
    tenant_id: i32,
    user_id: i32,
    status: String,
    total: i32,
    created_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Domain)]
#[domain(table = "categories")]
struct Category {
    #[domain(primary_key)]
    id: i32,
    tenant_id: i32,
    name: String,
    parent_id: Option<i32>,
}

#[derive(Debug, Creatable)]
struct CreateCategory {
    tenant_id: i32,
    name: String,
    parent_id: Option<i32>,
}

#[derive(Debug, PartialEq, Eq, Selectable)]
struct OrderWithUser {
    order_id: i32,
    total: i32,
    status: String,
    user_name: String,
    user_email: Option<String>,
}

#[derive(Debug, PartialEq, Eq, Selectable)]
struct UserWithOptionalOrder {
    user_id: i32,
    user_name: String,
    order_status: Option<String>,
    order_total: Option<i32>,
}

#[derive(Debug, PartialEq, Eq, Selectable)]
struct CategoryWithParent {
    id: i32,
    name: String,
    parent_name: Option<String>,
}

async fn seed_users_and_orders(pool: &PooledConnection) -> (User, User, User) {
    let t1 = Utc.with_ymd_and_hms(2025, 1, 1, 10, 0, 0).unwrap();
    let t2 = Utc.with_ymd_and_hms(2025, 1, 2, 10, 0, 0).unwrap();
    let t3 = Utc.with_ymd_and_hms(2025, 1, 3, 10, 0, 0).unwrap();

    let alice = CreateUser {
        tenant_id: 1,
        name: "Alice".to_string(),
        email: Some("alice@example.com".to_string()),
        created_at: t1,
    }
    .insert::<User>()
    .returning_entity(pool)
    .await
    .unwrap();

    let bob = CreateUser {
        tenant_id: 1,
        name: "Bob".to_string(),
        email: None,
        created_at: t2,
    }
    .insert::<User>()
    .returning_entity(pool)
    .await
    .unwrap();

    let carol_t2 = CreateUser {
        tenant_id: 2,
        name: "Carol".to_string(),
        email: Some("carol@example.com".to_string()),
        created_at: t3,
    }
    .insert::<User>()
    .returning_entity(pool)
    .await
    .unwrap();

    // Alice has two orders in tenant 1 (one paid, one draft) and a cross-tenant mismatched row
    // (tenant 2 pointing to Alice's id) to prove multi-column ON filters by tenant_id too.
    CreateOrder {
        tenant_id: 1,
        user_id: alice.id,
        status: "paid".to_string(),
        total: 150,
        created_at: t1,
    }
    .insert::<Order>()
    .execute(pool)
    .await
    .unwrap();

    CreateOrder {
        tenant_id: 1,
        user_id: alice.id,
        status: "draft".to_string(),
        total: 50,
        created_at: t2,
    }
    .insert::<Order>()
    .execute(pool)
    .await
    .unwrap();

    CreateOrder {
        tenant_id: 2,
        user_id: alice.id,
        status: "paid".to_string(),
        total: 999,
        created_at: t3,
    }
    .insert::<Order>()
    .execute(pool)
    .await
    .unwrap();

    // Carol (tenant 2) has one paid order
    CreateOrder {
        tenant_id: 2,
        user_id: carol_t2.id,
        status: "paid".to_string(),
        total: 300,
        created_at: t3,
    }
    .insert::<Order>()
    .execute(pool)
    .await
    .unwrap();

    // Bob has no orders
    (alice, bob, carol_t2)
}

#[tokio::test]
async fn test_inner_join_auto_qualifies_shared_columns_and_multi_column_on() {
    let pool = setup_test_db().await;
    let (alice, _bob, _carol) = seed_users_and_orders(&pool).await;

    // Both `users` and `orders` have `id`, `tenant_id`, and `created_at`.
    // Automatic table qualification eliminates PostgreSQL `column reference "id" is ambiguous`.
    let paid_orders = Order::select()
        .join_table::<User>(
            Order::COLUMNS.user_id.eq_col(User::COLUMNS.id)
                & Order::COLUMNS.tenant_id.eq_col(User::COLUMNS.tenant_id)
                & Order::COLUMNS.status.eq("paid".to_string()),
        )
        .filter(User::COLUMNS.tenant_id.eq(1) & Order::COLUMNS.total.gte(100))
        .order_by(Order::COLUMNS.created_at.desc())
        .order_by(Order::COLUMNS.id.asc())
        .all(&pool)
        .await
        .unwrap();

    assert_eq!(paid_orders.len(), 1);
    assert_eq!(paid_orders[0].user_id, alice.id);
    assert_eq!(paid_orders[0].tenant_id, 1);
    assert_eq!(paid_orders[0].total, 150);

    // Selecting joined table columns into a `Selectable` DTO
    let projected = Order::select()
        .join_table::<User>(
            Order::COLUMNS.user_id.eq_col(User::COLUMNS.id)
                & Order::COLUMNS.tenant_id.eq_col(User::COLUMNS.tenant_id),
        )
        .select_column_as(Order::COLUMNS.id, "order_id")
        .select_columns([
            SelectColumn::new(Order::COLUMNS.total),
            Order::COLUMNS.status.into(),
            User::COLUMNS.name.select_as("user_name"),
            User::COLUMNS.email.select_as("user_email"),
        ])
        .filter(Order::COLUMNS.status.eq("paid".to_string()))
        .order_by(User::COLUMNS.name.asc())
        .order_by(Order::COLUMNS.total.desc())
        .returning::<OrderWithUser>()
        .all(&pool)
        .await
        .unwrap();

    assert_eq!(projected.len(), 2);
    assert_eq!(projected[0].user_name, "Alice");
    assert_eq!(projected[0].total, 150);
    assert_eq!(
        projected[0].user_email.as_deref(),
        Some("alice@example.com")
    );
    assert_eq!(projected[1].user_name, "Carol");
    assert_eq!(projected[1].total, 300);
}

#[tokio::test]
async fn test_left_join_nullable_projection_reserved_keyword_aliases_and_distinct_count_exists() {
    let pool = setup_test_db().await;
    let (_alice, _bob, _carol) = seed_users_and_orders(&pool).await;

    // Use PostgreSQL reserved keywords ("user", "order") as table aliases to prove safe quoting.
    let u = User::COLUMNS.aliased("user");
    let o = Order::COLUMNS.aliased("order");

    let rows = User::select()
        .alias("user")
        .left_join_table_as::<Order>(
            "order",
            o.user_id.eq_col(u.id)
                & o.tenant_id.eq_col(u.tenant_id)
                & o.status.eq("paid".to_string()),
        )
        .select_column_as(u.id, "user_id")
        .select_column_as(u.name, "user_name")
        .select_column_as(o.status, "order_status")
        .select_column_as(o.total, "order_total")
        .filter(User::COLUMNS.tenant_id.eq(1)) // unaliased primary field auto-resolves to "user"
        .order_by(u.name.asc())
        .returning::<UserWithOptionalOrder>()
        .all(&pool)
        .await
        .unwrap();

    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0].user_name, "Alice");
    assert_eq!(rows[0].order_status.as_deref(), Some("paid"));
    assert_eq!(rows[0].order_total, Some(150));
    assert_eq!(rows[1].user_name, "Bob");
    assert_eq!(rows[1].order_status, None);
    assert_eq!(rows[1].order_total, None);

    // DISTINCT ON + count() + exists() on joined query with shared `id` column
    let distinct_users = User::select()
        .alias("user")
        .join_table_as::<Order>(
            "order",
            o.user_id.eq_col(u.id) & o.tenant_id.eq_col(u.tenant_id),
        )
        .distinct_on(u.id)
        .order_by(u.id.asc())
        .order_by(o.total.desc())
        .all(&pool)
        .await
        .unwrap();
    assert_eq!(distinct_users.len(), 2); // Alice and Carol (Alice deduplicated across 2 orders)

    let distinct_count = User::select()
        .alias("user")
        .join_table_as::<Order>(
            "order",
            o.user_id.eq_col(u.id) & o.tenant_id.eq_col(u.tenant_id),
        )
        .distinct()
        .count(&pool)
        .await
        .unwrap();
    assert_eq!(distinct_count, 2);

    let has_big_order = User::select()
        .alias("user")
        .join_table_as::<Order>(
            "order",
            o.user_id.eq_col(u.id) & o.tenant_id.eq_col(u.tenant_id),
        )
        .filter(o.total.gt(200))
        .exists(&pool)
        .await
        .unwrap();
    assert!(has_big_order);

    let has_huge_order = User::select()
        .alias("user")
        .join_table_as::<Order>(
            "order",
            o.user_id.eq_col(u.id) & o.tenant_id.eq_col(u.tenant_id),
        )
        .filter(o.total.gt(500))
        .exists(&pool)
        .await
        .unwrap();
    assert!(!has_huge_order); // The 999 order had mismatched tenant_id so it is excluded!
}

#[tokio::test]
async fn test_self_join_with_nullable_fk_eq_col() {
    let pool = setup_test_db().await;

    let root = CreateCategory {
        tenant_id: 1,
        name: "Electronics".to_string(),
        parent_id: None,
    }
    .insert::<Category>()
    .returning_entity(&pool)
    .await
    .unwrap();

    let child = CreateCategory {
        tenant_id: 1,
        name: "Laptops".to_string(),
        parent_id: Some(root.id),
    }
    .insert::<Category>()
    .returning_entity(&pool)
    .await
    .unwrap();

    let _leaf = CreateCategory {
        tenant_id: 1,
        name: "Ultrabooks".to_string(),
        parent_id: Some(child.id),
    }
    .insert::<Category>()
    .returning_entity(&pool)
    .await
    .unwrap();

    let c = Category::COLUMNS.aliased("c");
    let p = Category::COLUMNS.aliased("p");

    // `c.parent_id` is `Field<Option<i32>>`, `p.id` is `Field<i32>` -> `eq_col` accepts both!
    let rows = Category::select()
        .alias("c")
        .left_join_table_as::<Category>("p", c.parent_id.eq_col(p.id))
        .select_column(c.id)
        .select_column(c.name)
        .select_column_as(p.name, "parent_name")
        .filter(c.tenant_id.eq(1))
        .order_by(c.id.asc())
        .returning::<CategoryWithParent>()
        .all(&pool)
        .await
        .unwrap();

    assert_eq!(rows.len(), 3);
    assert_eq!(rows[0].name, "Electronics");
    assert_eq!(rows[0].parent_name, None);
    assert_eq!(rows[1].name, "Laptops");
    assert_eq!(rows[1].parent_name.as_deref(), Some("Electronics"));
    assert_eq!(rows[2].name, "Ultrabooks");
    assert_eq!(rows[2].parent_name.as_deref(), Some("Laptops"));
}

#[tokio::test]
async fn test_join_with_tuple_cursor_group_by_and_aliased_row_lock() {
    let pool = setup_test_db().await;
    let (alice, _bob, _carol) = seed_users_and_orders(&pool).await;

    // Tuple cursor comparison over a JOIN query qualifies both tuple columns automatically.
    let o = Order::COLUMNS.aliased("o");
    let u = User::COLUMNS.aliased("u");
    let cutoff = Utc.with_ymd_and_hms(2025, 1, 2, 0, 0, 0).unwrap();

    let before_cutoff = Order::select()
        .alias("o")
        .join_table_as::<User>(
            "u",
            o.user_id.eq_col(u.id) & o.tenant_id.eq_col(u.tenant_id),
        )
        .filter(tuple2(o.created_at, o.id).lt((cutoff, i32::MAX)))
        .order_by(o.created_at.desc())
        .order_by(o.id.desc())
        .all(&pool)
        .await
        .unwrap();
    assert_eq!(before_cutoff.len(), 1);
    assert_eq!(before_cutoff[0].user_id, alice.id);
    assert_eq!(before_cutoff[0].total, 150);

    // GROUP BY on primary key in a JOIN query
    let grouped_users = User::select()
        .alias("u")
        .join_table_as::<Order>(
            "o",
            o.user_id.eq_col(u.id) & o.tenant_id.eq_col(u.tenant_id),
        )
        .group_by(u.id)
        .order_by(u.id.asc())
        .all(&pool)
        .await
        .unwrap();
    assert_eq!(grouped_users.len(), 2);

    // Row-level locking with aliased primary table + LEFT JOIN targets `"u"` cleanly on Postgres
    let mut conn = pool.get().await.unwrap();
    let tx = conn.begin().await.unwrap();
    let locked = User::select()
        .alias("u")
        .left_join_table_as::<Order>(
            "o",
            o.user_id.eq_col(u.id) & o.tenant_id.eq_col(u.tenant_id),
        )
        .filter(u.id.eq(alice.id))
        .for_update_skip_locked()
        .all(&tx)
        .await
        .unwrap();
    assert!(!locked.is_empty());
    assert_eq!(locked[0].id, alice.id);

    // Locking the nullable side `"o"` of the LEFT JOIN is rejected before hitting Postgres
    let err = User::select()
        .alias("u")
        .left_join_table_as::<Order>("o", o.user_id.eq_col(u.id))
        .for_update_of(["o"])
        .all(&tx)
        .await
        .unwrap_err();
    assert!(matches!(err, Error::InvalidQuery(_)));

    tx.commit().await.unwrap();
}

#[tokio::test]
async fn test_inline_join_alias_resolves_unaliased_fields() {
    let pool = setup_test_db().await;
    let (alice, _bob, carol) = seed_users_and_orders(&pool).await;

    // `join("users u", ...)` with no `.aliased("u")`: `users` appears once in FROM/JOIN, so its
    // columns resolve to the inline alias `u` in ON, WHERE, ORDER BY, and the projection.
    let paid_orders = Order::select()
        .join(
            "users u",
            Order::COLUMNS.user_id.eq_col(User::COLUMNS.id)
                & Order::COLUMNS.tenant_id.eq_col(User::COLUMNS.tenant_id),
        )
        .filter(Order::COLUMNS.status.eq("paid".to_string()) & User::COLUMNS.tenant_id.eq(2))
        .order_by(User::COLUMNS.name.asc())
        .all(&pool)
        .await
        .unwrap();
    assert_eq!(paid_orders.len(), 1);
    assert_eq!(paid_orders[0].user_id, carol.id);
    assert_eq!(paid_orders[0].total, 300);

    // `AS` form on a LEFT JOIN, plus count() / exists()
    let left_joined = || {
        User::select().left_join(
            "orders AS o",
            Order::COLUMNS.user_id.eq_col(User::COLUMNS.id)
                & Order::COLUMNS.tenant_id.eq_col(User::COLUMNS.tenant_id),
        )
    };
    let alice_orders = left_joined()
        .filter(User::COLUMNS.id.eq(alice.id))
        .count(&pool)
        .await
        .unwrap();
    assert_eq!(alice_orders, 2);
    assert!(
        left_joined()
            .filter(Order::COLUMNS.total.eq(300))
            .exists(&pool)
            .await
            .unwrap()
    );
}

#[tokio::test]
async fn test_self_join_unaliased_field_is_rejected_before_query() {
    let pool = setup_test_db().await;

    let c = Category::COLUMNS.aliased("c");
    let p = Category::COLUMNS.aliased("p");

    // `categories` appears twice, so a field without `.aliased(...)` could mean `c` or `p`.
    let err = Category::select()
        .alias("c")
        .left_join_table_as::<Category>("p", c.parent_id.eq_col(p.id))
        .filter(Category::COLUMNS.tenant_id.eq(1))
        .all(&pool)
        .await
        .unwrap_err();
    assert!(matches!(&err, Error::InvalidQuery(msg) if msg.contains("ambiguous")));

    // An inline alias cannot disambiguate a repeated table either.
    let err = Category::select()
        .alias("c")
        .left_join("categories p", c.parent_id.eq_col(p.id))
        .count(&pool)
        .await
        .unwrap_err();
    assert!(matches!(&err, Error::InvalidQuery(msg) if msg.contains("join_as")));
}
