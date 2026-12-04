# Conservator ORM

A lightweight, type-safe ORM for PostgreSQL built on `tokio-postgres`.

## Features

- 🚀 Built on `tokio-postgres` for high performance
- 🔒 Type-safe query builders with compile-time guarantees
- 📦 Connection pooling via `deadpool-postgres`
- 🎯 Derive macros for minimal boilerplate
- 💡 Active Record and Query Builder patterns
- 🔧 Extensible type system via `SqlType` trait

## Quick Start

### Installation

```toml
[dependencies]
conservator = "0.2"
tokio = { version = "1", features = ["full"] }
```

### Connection Pool & TLS

```rust
use conservator::PooledConnection;

// Create connection pool from URL (supports ?sslmode=disable|prefer|require|verify-ca|verify-full,
// sslrootcert, application_name, and connect_timeout)
// PooledConnection is Clone (Arc-backed) and implements safe Debug without exposing credentials.
let pool = PooledConnection::from_url("postgres://user:pass@localhost:5432/dbname")?;

// Get a connection
let conn = pool.get().await?;

// Or use pool directly (acquires connection per query)
let users = User::select().all(&pool).await?;
```

#### Enabling TLS (`tls-rustls`)

TLS support is opt-in via the `tls-rustls` feature (powered by `rustls` + `tokio-postgres-rustls` + `webpki-roots`):

```toml
[dependencies]
# Default TLS backend: rustls + aws-lc-rs (compiles AWS-LC, so a C compiler is required; see the NASM note below)
conservator = { version = "0.2", features = ["tls-rustls"] }

# Alternative: rustls + ring (when building AWS-LC is not an option, or for a lighter build)
# conservator = { version = "0.2", features = ["tls-rustls-ring"] }
```

```rust
use conservator::PooledConnection;

// Connect to a TLS-enabled PostgreSQL server using bundled Mozilla WebPKI roots (recommended for production)
let pool = PooledConnection::from_url(
    "postgres://user:pass@db.example.com:5432/dbname?sslmode=verify-full",
)?;

// Or verify against a private CA bundle via sslrootcert:
let private_ca_pool = PooledConnection::from_url(
    "postgres://user:pass@db.internal:5432/dbname?sslmode=verify-full&sslrootcert=/etc/ssl/pg-ca.pem",
)?;
```

> **Production recommendation:** Always use `sslmode=verify-full` (adding `sslrootcert=/path/to/ca.pem` for private CAs) in production to protect against man-in-the-middle attacks.

`sslmode` semantics compared with PostgreSQL `libpq`:

| `sslmode` | `libpq` | `conservator` (`tls-rustls` enabled) | `conservator` (default features) |
|---|---|---|---|
| *(omitted)* | `prefer` (`verify-full` if `sslrootcert=system`) | Plaintext (`NoTls`), or `verify-full` if `sslrootcert=system` | Plaintext (`NoTls`), or `Err(Error::Tls)` if `sslrootcert=system` |
| `disable` | Plaintext only | Plaintext (`NoTls`); rejects `sslrootcert=system` | Plaintext (`NoTls`); rejects `sslrootcert=system` |
| `prefer` | Try TLS (no cert check); fallback to plaintext | Try TLS (no cert check); fallback on `'N'`; rejects `sslrootcert=system` | Plaintext (`NoTls`); rejects `sslrootcert=system` |
| `require` | Require TLS (no cert check; `verify-ca` if PEM `sslrootcert` set) | Require TLS (no cert check; `verify-ca` if PEM `sslrootcert` set; rejects `sslrootcert=system`) | `Err(Error::Tls)` (`UrlParse` for `sslrootcert=system`) |
| `verify-ca` | Require TLS + CA chain check (`sslrootcert` required) | Require TLS + CA chain check (explicit PEM `sslrootcert` required) | `Err(Error::Tls)` (`UrlParse` if `sslrootcert` missing/`system`) |
| `verify-full` | Require TLS + CA chain + hostname check | Require TLS + CA chain + hostname check (PEM `sslrootcert` or bundled `webpki-roots` when omitted/`system`) | `Err(Error::Tls)` |

Notes:
- `connect_timeout=0` disables the connection timeout (matching `libpq`).
- `sslrootcert=system` maps to bundled Mozilla `webpki-roots` (rather than reading the OS trust store as `libpq` does) and, matching `libpq`, requires (and defaults an omitted `sslmode` to) `sslmode=verify-full`; weaker modes (`disable`, `prefer`, `require`, `verify-ca`) return `Error::UrlParse`.
- `sslmode=verify-ca` requires an explicit PEM file path via `sslrootcert` (omitting it returns `Error::UrlParse` so public CAs are never trusted without hostname verification).
- `sslnegotiation=postgres` and `sslnegotiation=direct` are accepted (`direct` falls back to standard PostgreSQL `SSLRequest` negotiation without weakening TLS verification, and requires `require`, `verify-ca`, or `verify-full`, matching `libpq`); other values or weak `sslmode` combinations return `Error::UrlParse`.
- `channel_binding=disable|prefer|require` is mapped to `deadpool_postgres::Config::channel_binding` (and explicitly forwarded into `tokio_postgres::Config` alongside `target_session_attrs` and `load_balance_hosts`).
- Common `libpq` query parameters are mapped directly to `deadpool-postgres` / `tokio-postgres`: `application_name`, `fallback_application_name`, `options`, `connect_timeout`, `tcp_user_timeout`, `keepalives`, `keepalives_idle`, `keepalives_interval`, `keepalives_count` / `keepalives_retries`, `target_session_attrs` (`any`, `read-write`, `read-only`), `load_balance_hosts` (`disable`, `random`), `hostaddr`, query overrides for `user`/`password`/`dbname`/`port`, `gssencmode=disable`, and `sslsni=1`. IPv6 literal hosts (`[::1]`) are unwrapped automatically for `tokio-postgres`.
- As in `libpq`, `fallback_application_name` is used whenever `application_name` is absent or empty, regardless of parameter order, and a URL with `hostaddr` but no host in the authority (`postgres:///db?hostaddr=10.0.0.5`) connects to that address without SNI; `sslmode=verify-full` (including the default from `sslrootcert=system`) is rejected there, because there is no host name to verify.
- The host is percent-decoded too, so a Unix socket directory can be given as `postgresql://%2Fvar%2Frun%2Fpostgresql/db`. PostgreSQL never offers TLS on Unix sockets, so use `sslmode=disable` or `prefer` (or omit it) there: `require` and `verify-*` fail to connect. This is stricter than `libpq`, which ignores `sslmode` for sockets.
- Every query parameter must have the form `key=value`: a bare key such as `?user` returns `Error::UrlParse` instead of clearing the value. Values may themselves contain `=` (e.g. `options=-c%20search_path%3Dapp`), and empty segments (`&&`, a trailing `&`) are ignored.
- Percent-encoded `user`, `password`, `dbname`, and query parameter keys/values are decoded per RFC 3986 (`+` is preserved literally; encode literal `%` as `%25`; malformed `%` escapes, NUL bytes, or invalid UTF-8 return `Error::UrlParse` without leaking credential values).
- **Crypto provider & build requirements (`tls-rustls` vs `tls-rustls-ring`)**: `tls-rustls` uses `aws-lc-rs`, which compiles AWS-LC from C sources, so a C compiler is required (GCC/Clang on Linux/macOS, MSVC on Windows). On Windows x86-64, prebuilt NASM objects are used automatically; NASM itself is only needed on 32-bit x86 Windows or when `AWS_LC_SYS_PREBUILT_NASM=0` is set. Use `tls-rustls-ring` to select `ring` instead when building AWS-LC is not an option (for example 32-bit Windows without NASM, or a constrained cross-compilation toolchain) or for a lighter build. When both `tls-rustls` and `tls-rustls-ring` are enabled, `conservator` uses `aws-lc-rs`.
- **Process-default `CryptoProvider`**: `conservator` builds every `rustls::ClientConfig` with `builder_with_provider(...)`, so its own connectors never rely on rustls' process-default provider and cannot panic for lack of one. As a library it deliberately does not install a process default. If the final binary enables both rustls providers (`ring` and `aws_lc_rs`, e.g. both `conservator` TLS features, or `tls-rustls-ring` next to another dependency that uses rustls' default features), rustls cannot pick a default, and other crates that call `ClientConfig::builder()` or `CryptoProvider::get_default()` panic at runtime unless the application installs one at startup, for example `rustls::crypto::aws_lc_rs::default_provider().install_default()`.
- **MSRV note for `tls-rustls` / `tls-rustls-ring`**: Enabling either TLS feature pulls in `tokio-postgres-rustls` `0.14` → `sha2` `0.11`, whose newer `0.11.x` patch releases require Rust 1.88. Downstream workspaces using Cargo `resolver = "2"` on Rust 1.85–1.87 should switch to `resolver = "3"` (or `incompatible-rust-versions = "fallback"`) or pin `sha2 = "=0.11.0"` (`cargo update -p sha2 --precise 0.11.0`).
- Query parameter names are strictly lowercase and fail closed (matching `libpq`): uppercase/mixed-case variants (e.g. `SSLMODE`, `sslMode`), valid-in-`libpq` but unsupported parameters (e.g. `sslcert`, `sslkey`, `sslpassword`, `sslcrl`, `sslcrldir`, `host`, `passfile`, `service`, `ssl`, `min_protocol_version`, `max_protocol_version`), and unrecognized query parameters all return distinct `Error::UrlParse` errors rather than being silently ignored; use `PooledConnection::from_config` / `from_config_with_tls` for unsupported options.
- For client certificates (mTLS) or advanced `rustls` settings, pass a custom connector via `PooledConnection::from_url_with_tls(url, tls)` or `PooledConnection::from_config_with_tls(config, tls)`. When constructing a custom `rustls::ClientConfig`, prefer `ClientConfig::builder_with_provider(...)` so it does not depend on the process-default provider (see above).

#### Pool Size, Timeouts, and Recycling

`from_url` uses the `deadpool-postgres` pool defaults: `max_size` of twice the number of logical CPUs, no wait/create/recycle timeouts, and `RecyclingMethod::Fast` (a returned connection is only checked with `is_closed()`). To set them together with a URL, use `from_url_with_pool_config`; the URL is parsed and validated exactly as by `from_url`. Read the effective settings back from any handle:

```rust
use conservator::PooledConnection;
use deadpool_postgres::{ManagerConfig, PoolConfig, RecyclingMethod, Timeouts};
use std::time::Duration;

let mut pool_config = PoolConfig::new(16); // max_size
pool_config.timeouts = Timeouts {
    wait: Some(Duration::from_secs(5)),    // waiting for a free connection
    create: Some(Duration::from_secs(5)),  // opening a new connection
    recycle: Some(Duration::from_secs(1)), // recycling a returned connection
};
let pool = PooledConnection::from_url_with_pool_config(
    "postgres://user:pass@localhost:5432/dbname?sslmode=verify-full",
    pool_config,
    ManagerConfig { recycling_method: RecyclingMethod::Verified },
)?;

assert_eq!(pool.max_size(), 16);                    // live value, follows pool().resize(n)
assert_eq!(pool.timeouts().wait, Some(Duration::from_secs(5)));
assert_eq!(pool.recycling_method(), Some(&RecyclingMethod::Verified));
```

- Pass `PoolConfig::default()` / `ManagerConfig::default()` to keep a default; both together build the same pool as `from_url`.
- `recycling_method()` / `manager_config()` return `None` only for handles created with `PooledConnection::from(pool)`, because `deadpool-postgres` does not expose the manager config of an existing pool. They read back the config given to `from_config` / `from_config_with_tls` (`config.manager`) as well.
- `max_size` must be at least 1: `from_url_with_pool_config` rejects `max_size = 0` with `Error::InvalidPoolConfig` (a pool of 0 connections never hands one out). `from_config` / `from_config_with_tls` do not validate it, so check `config.pool` yourself there. Set `timeouts.wait` in production so a saturated pool returns a timeout error instead of waiting forever.
- `RecyclingMethod::Clean` runs session-level statements (`RESET ALL`, `pg_advisory_unlock_all()`, `DISCARD TEMP`, ...) on every checkout; do not use it behind a transaction-pooling proxy (see [Using with PgBouncer](#using-with-pgbouncer-transaction-pooling)).
- A `RecyclingMethod::Custom` query must not contain `DISCARD ALL` or `DEALLOCATE`: they drop the server-side prepared statements while the statement cache still holds them, so later cache hits fail with `prepared statement ... does not exist` (SQLSTATE `26000`, not retried automatically).

#### Discarding a Connection

A `Connection` you drop goes back to the pool for the next `get()`. When its session must not be reused, call `conn.discard()` instead. It takes the connection out of the pool for good:

- **The pool slot is free at once** and the connection is never handed out again: `status().size` drops by one, and a later `get()` opens a fresh connection.
- **The session ends only once no reply is pending on it.** With nothing in flight it is closed right away, and PostgreSQL rolls back any transaction still open on it. If a statement is still awaiting its reply, such as a `COMMIT` whose wait you abandoned, the socket stays open in the background until that reply arrives or the connection fails, and the server completes the statement normally: **a `COMMIT` that timed out may still be applied**. Report its outcome as unknown, never as rolled back.
- Until such a session ends, the process may hold more server connections than `max_size`; leave headroom in the server's connection budget.
- A `Transaction` borrows the connection, so finish it (commit, roll back, drop, or drop its `commit()` future, as below) before calling `discard`; the compiler rejects the other order.

The typical case is a `COMMIT` that gets no reply within your deadline: its outcome is unknown and the server may still be working on it, so the session must not be handed to the next caller.

```rust
use std::time::Duration;

let mut conn = pool.get().await?;
let tx = conn.begin().await?;
// ... statements on `tx` ...
let outcome = tokio::time::timeout(Duration::from_secs(5), tx.commit()).await;
match outcome {
    Ok(committed) => committed?,
    Err(_elapsed) => {
        // The COMMIT may still be applied: never reuse this session, and report the
        // outcome as unknown (not as rolled back) to the caller.
        conn.discard();
    }
}
```

#### Prepared Statement Caching

Pooled connections and transactions automatically reuse prepared statements via `deadpool-postgres`'s per-connection `StatementCache` (`prepare_cached`), avoiding repeated `Parse + Describe` round trips for identical queries.

- **Bounded per-connection LRU (default: `256`)**: Each physical connection caches up to `DEFAULT_STATEMENT_CACHE_CAPACITY` (`256`) distinct SQL strings by default (configurable via `.with_statement_cache_capacity(n)` / `.set_statement_cache_capacity(n)`). When the limit is exceeded, the least-recently-used statement is evicted and closed on the PostgreSQL server (`Close + Sync`). `SelectBuilder` also binds `LIMIT` and `OFFSET` as parameters (`LIMIT $n OFFSET $m`) so paginated queries share a single cached statement; variable-length `IN (...)` lists and `insert_many` batches are bounded by the LRU cap.
- **Automatic DDL `0A000` recovery**: Outside a transaction (`Connection` / `PooledConnection`), if a cached statement fails with PostgreSQL SQLSTATE `0A000` (`cached plan must not change result type`), `conservator` evicts the stale statement and retries the query once. Inside a `Transaction`, `conservator` evicts the stale statement and returns the error as-is because PostgreSQL has already aborted the transaction. You can also flush all cached statements across the pool at any time with `pool.clear_statement_cache()`.
- **Disabling caching (`.with_statement_cache(false)` or capacity `0`)**: Every query prepares a fresh statement, executes it, and immediately closes it on drop. Server-side statements do not accumulate on the connection, and queries never encounter stale cached plans after DDL.
- **PgBouncer & transaction-mode poolers**: Disabling this cache does **not** make `conservator` compatible with PgBouncer `pool_mode = transaction` when `max_prepared_statements = 0`, because `tokio-postgres` still uses named prepared statements for parameterized `&str` queries. For PgBouncer transaction pooling, use **PgBouncer ≥ 1.21 with `max_prepared_statements > 0`** (where statement caching can stay enabled) or switch to **session pooling (`pool_mode = session`)**.
- **Raw `deadpool_postgres` types**: Using `deadpool_postgres::Client` or `deadpool_postgres::Transaction` directly as an `Executor` always caches statements via `prepare_cached` with no toggle, LRU eviction, or `0A000` retry. Use `conservator::PooledConnection`, `Connection`, and `Transaction` for cache controls.

```rust
use conservator::PooledConnection;

// Tune per-connection LRU capacity (default: 256)
let pool = PooledConnection::from_url("postgres://user:pass@localhost:5432/dbname")?
    .with_statement_cache_capacity(512);

// Or disable caching so every query prepares + executes + closes immediately
let uncached_pool = PooledConnection::from_url("postgres://user:pass@localhost:5432/dbname")?
    .with_statement_cache(false);
```
### Define Domain Entity

```rust
use conservator::Domain;

#[derive(Debug, Domain)]
#[domain(table = "users")]
pub struct User {
    #[domain(primary_key)]
    pub id: i32,
    pub name: String,
    pub email: String,
}
```

The `#[derive(Domain)]` macro automatically generates:
- `Selectable` trait implementation (with `COLUMN_NAMES` and `from_row`)
- `Domain` trait implementation with CRUD methods
- An inherent `COLUMNS` constant with one typed `Field<T>` per column
- `OwnedDomain` / `SoftDeleteDomain` implementations for fields marked `#[domain(owner)]` /
  `#[domain(soft_delete)]` (see below)

#### Owner and Soft-Delete Columns for Generic Code

`User::COLUMNS` is an inherent constant, so generic code bounded by `D: Domain` cannot see it.
Mark the column that scopes rows to an owner with `#[domain(owner)]` and a nullable soft-delete
column with `#[domain(soft_delete)]`; the derive then implements `OwnedDomain`
(`D::Owner`, `D::OWNER_COLUMN`, `row.owner()`) and `SoftDeleteDomain` (`D::DeletedAt`,
`D::SOFT_DELETE_COLUMN`), and generic code can build scoped queries through the traits alone:

```rust
use chrono::{DateTime, Utc};
use conservator::{Domain, OwnedDomain, SelectBuilder, SoftDeleteDomain};
use uuid::Uuid;

#[derive(Debug, Domain)]
#[domain(table = "orders")]
pub struct Order {
    #[domain(primary_key)]
    pub id: i64,
    #[domain(owner)]
    pub tenant_id: Uuid,
    #[domain(soft_delete)]
    pub deleted_at: Option<DateTime<Utc>>, // NULL = live row
    pub total_cents: i64,
}

fn scoped<D>(owner: D::Owner) -> SelectBuilder<D>
where
    D: Domain + OwnedDomain + SoftDeleteDomain,
{
    D::select()
        .filter(D::OWNER_COLUMN.eq(owner))
        .filter(D::SOFT_DELETE_COLUMN.is_null())
}

// SELECT ... FROM orders WHERE ("tenant_id" = $1 AND "deleted_at" IS NULL)
let live_orders = scoped::<Order>(tenant_id).all(&pool).await?;

// Check the owner of a new value before a plain insert (not a guard for save / upsert, see below)
fn belongs_to<D: OwnedDomain>(row: &D, current: &D::Owner) -> bool
where
    D::Owner: PartialEq,
{
    row.owner() == current
}
```

Rules:

- At most one `owner` and one `soft_delete` field per entity, and not on the same field.
- The owner column may be the primary key. Keep it `NOT NULL`: with an `Option<T>` owner,
  `OWNER_COLUMN.eq(None)` matches no row, so rows without an owner are invisible to scoped
  queries rather than shared.
- The soft-delete field must be written as `Option<T>` (any other type, including a type alias,
  is a compile error) and cannot be the primary key.
- Entities without these attributes do not implement the traits, so passing them to such generic
  code fails to compile.

Nothing is filtered automatically: `find_by_pk` / `fetch_one_by_pk` / `fetch_all` /
`delete_by_pk` / `save` do not add these filters, so don't expose them directly from a scoped
repository.

`row.owner()` is the owner of the value in memory, not of the row that already has the same key
in the database. Checking it guards a plain `insert` (a key conflict fails with a unique
violation), but not writes that match an existing row by key:

- `save()` runs `UPDATE .. SET <every non-primary-key column> WHERE <pk> = $n` with no owner
  condition. A value carrying another owner's primary key and the current owner passes the check
  and overwrites that row, moving it to the current owner (`save()` also writes the soft-delete
  column back, so it can restore a soft-deleted row). Don't call `save()` on values whose primary
  key comes from untrusted input.
- `on_conflict_do_update` has no owner condition either. Don't use it for owner-scoped upserts
  unless the conflict target includes the owner column (a unique index on `(owner, ..)`), so a
  conflict with another owner's row fails instead of updating it.
- Update with the owner in the filter and check the affected row count, or lock the row first
  with an owner-scoped `select().for_update()` in the same transaction and then modify and write
  back the value that select returned, not the incoming one:

```rust
let pk: Field<D::PrimaryKey> = Field::new(D::PK_FIELD_NAME, D::TABLE_NAME, true);
let affected = D::update()
    .set(D::SOFT_DELETE_COLUMN, Some(now))
    .filter(D::OWNER_COLUMN.eq(current) & pk.eq(id) & D::SOFT_DELETE_COLUMN.is_null())
    .execute(&tx)
    .await?;
if affected != 1 { /* not found, not yours, or already deleted */ }
```

### Auto-generated Methods

- `find_by_pk` - return optional entity
- `fetch_one_by_pk` - return entity or raise
- `fetch_all` - return all entities
- `delete_by_pk` - delete by primary key
- `update` - save entity changes to database (Active Record style)

### Define Creatable

```rust
use conservator::Creatable;

#[derive(Debug, Creatable)]
pub struct CreateUser {
    pub name: String,
    pub email: String,
}
```

## Query Builders

Conservator provides type-safe query builders for SELECT, INSERT, UPDATE, and DELETE operations.

### SELECT

```rust
// Simple select
let users = User::select()
    .filter(User::COLUMNS.name.like("John%"))
    .order_by(User::COLUMNS.id)  // Default ascending
    .limit(10)
    .all(&pool)
    .await?;

// Find one
let user = User::select()
    .filter(User::COLUMNS.id.eq(1))
    .one(&pool)
    .await?;

// Order by with explicit direction
let users = User::select()
    .order_by(User::COLUMNS.created_at.desc())  // Explicit descending
    .order_by(User::COLUMNS.name)               // Default ascending
    .all(&pool)
    .await?;

// Row-level locking inside a transaction (defaults to OF <primary_table> to avoid
// unintentionally locking joined tables)
use conservator::{RowLockStrength, RowLockWait};

let next_job = Job::select()
    .filter(Job::COLUMNS.status.eq("pending".to_string()))
    .order_by(Job::COLUMNS.id)
    .limit(1)
    .for_update_skip_locked()
    .optional(&tx)
    .await?;

// All four lock strengths & wait policies:
// .for_update(), .for_no_key_update(), .for_share(), .for_key_share(),
// .for_update_skip_locked(), .for_update_nowait(),
// .lock(RowLockStrength::KeyShare, RowLockWait::NoWait),
// .lock_of(RowLockStrength::Update, RowLockWait::SkipLocked, ["jobs", "projects"]),
// .for_update_of(["jobs", "projects"])
// Note: try_build(), one(), all(), and optional() validate locking rules (rejecting
// DISTINCT, GROUP BY, empty OF lists, or nullable sides of outer joins with Error::InvalidQuery).
```

#### JOINs, Table Aliases, and Joined Projections

`SelectBuilder` supports `INNER JOIN`, `LEFT JOIN`, and `RIGHT JOIN` with table aliases, type-safe column-to-column comparisons (`Field::eq_col`, `ne_col`, `gt_col`, `lt_col`, `gte_col`, `lte_col` — also supporting nullable foreign keys `Field<Option<T>>` compared with `Field<T>`), multi-column `ON` predicates, automatic table qualification across `SELECT`, `ON`, `WHERE`, `GROUP BY`, `ORDER BY`, `DISTINCT ON`, `count()`, and `exists()`, and explicit joined-column projections:

```rust
use conservator::Selectable;

#[derive(Debug, Selectable)]
pub struct OrderWithUser {
    pub order_id: i32,
    pub total: i32,
    pub user_name: String,
    pub user_email: Option<String>,
}

// Aliased JOIN with multi-column ON and projected columns from both tables
let o = Order::COLUMNS.aliased("o");
let u = User::COLUMNS.aliased("u");

let rows: Vec<OrderWithUser> = Order::select()
    .alias("o")
    .join_table_as::<User>(
        "u",
        o.user_id.eq_col(u.id) & o.tenant_id.eq_col(u.tenant_id),
    )
    .select_column_as(o.id, "order_id")
    .select_column(o.total)
    .select_column_as(u.name, "user_name")
    .select_column_as(u.email, "user_email")
    .filter(o.tenant_id.eq(tenant_id))
    .order_by(o.id.desc())
    .returning::<OrderWithUser>()
    .all(&pool)
    .await?;

// Self-join using distinct aliases (nullable parent_id: Field<Option<i32>> vs id: Field<i32>)
let c = Category::COLUMNS.aliased("c");
let p = Category::COLUMNS.aliased("p");

let tree = Category::select()
    .alias("c")
    .left_join_table_as::<Category>("p", c.parent_id.eq_col(p.id))
    .select_column(c.id)
    .select_column(c.name)
    .select_column_as(p.name, "parent_name")
    .returning::<CategoryWithParent>()
    .all(&pool)
    .await?;
```

How column references resolve once a query has a JOIN or an `.alias()`:

- A field qualified with `.aliased("x")` always renders as `"x"."col"`.
- An unaliased field of a table that appears **once** in `FROM`/`JOIN` uses that entry's alias (`.alias(...)`, `join_as(...)`, or an inline alias such as `.join("users u", ...)`), or the table name if the entry has no alias.
- An unaliased field of a table that appears **more than once** (a self-join, or the same table joined twice) is ambiguous: `try_build()` and the execution methods return `Error::InvalidQuery`. Qualify every column of that table with `.aliased(...)`, giving the primary table an `.alias(...)` if needed. Inline aliases are rejected for such a table; use `join_as(...)`.
- Tables are compared by name and, when both sides are schema-qualified, by schema: `app.users` and `audit.users` are different tables, while an unqualified `users` may be either.
- Only the inline alias forms `table alias` and `table AS alias` are recognized. For anything else (`projects * p`, `projects AS p (a, b)`, a subquery), use `join_as(...)` and qualify the columns with `.aliased(...)`.
- An inline alias follows SQL identifier folding: `.join("projects P", ...)` is referenced as `p`. Every `.aliased(...)` name and `for_update_of` / `lock_of` target must match a table or alias in `FROM`/`JOIN` exactly, otherwise `try_build()` returns `Error::InvalidQuery`.

Other things to keep in mind:

- Prefer `join_table::<J>()` / `join_table_as::<J>()`. The string-taking `join` / `join_as` family only accepts a `&'static str` table name, because it is spliced into the SQL as written.
- `eq_col` renders a plain `=`, and `NULL = NULL` is not true: two `Field<Option<T>>` keys that are both `NULL` never match (an `INNER JOIN` drops the row, a `LEFT JOIN` leaves the right side `NULL`). For a `NULL`-safe join, use `Expression::raw("\"a\".\"x\" IS NOT DISTINCT FROM \"b\".\"y\"", vec![])`.
- `Expression::raw` fragments are emitted verbatim and never table-qualified. Write the relation yourself (`"o"."status" = {}`), or PostgreSQL reports `column reference "..." is ambiguous` when several joined tables share the column.
- `select_column`, `select_column_as`, and `select_columns` check that every column `Returning` needs is present under a unique name, but not that its SQL type matches the DTO field; a mismatch only shows up as a `FromSql` error when rows are decoded.

**When to use `#[sql]` instead:** `SelectBuilder` validates alias uniqueness and that every column name required by `Returning` is present in `.select_column*()`, but Rust cannot statically verify that each aliased column's SQL type matches the target `Selectable` DTO field type, nor express aggregate projections (`SUM`/`COUNT` columns), `HAVING`, window functions, or CTEs (`WITH`). For complex multi-table JOINs, use `#[sql]` paired with a `#[derive(Selectable)]` DTO.

#### Custom Return Type with `Selectable`

Use `#[derive(Selectable)]` to define lightweight projection types:

```rust
use conservator::Selectable;

#[derive(Debug, Selectable)]
pub struct UserSummary {
    pub id: i32,
    pub name: String,
}

// Use .returning() to switch return type
let summaries: Vec<UserSummary> = User::select()
    .returning::<UserSummary>()
    .filter(User::COLUMNS.active.eq(true))
    .all(&pool)
    .await?;
```

### INSERT & Upsert (`ON CONFLICT`)

```rust
use conservator::ConflictTarget;

// Single insert - returning affected row count (no RETURNING)
let affected = CreateUser { name: "test".into(), email: "a@b.com".into() }
    .insert::<User>()
    .execute(&pool)
    .await?;

// Single insert - returning primary key
let pk = CreateUser { name: "test".into(), email: "a@b.com".into() }
    .insert::<User>()
    .returning_pk(&pool)
    .await?;

// Single insert - returning entity (with optional per-column SQL expressions via set_raw)
let user = CreateUser { name: "test".into(), email: "a@b.com".into() }
    .insert::<User>()
    .set_raw(User::COLUMNS.created_at, "now()", vec![])
    .returning_entity(&pool)
    .await?;

// Idempotent insert (safe inside transactions; returns Ok(None) on conflict without aborting tx)
let maybe_user = CreateUser { name: "test".into(), email: "a@b.com".into() }
    .insert::<User>()
    .on_conflict_do_nothing(ConflictTarget::columns(["email"]))
    .returning_entity_optional(&pool)
    .await?;

// Upsert refreshing a server-side timestamp via set_raw + EXCLUDED (recommended pattern:
// columns added via set_raw are part of the effective INSERT list validated by on_conflict_do_update)
let upserted = CreateUser { name: "updated".into(), email: "a@b.com".into() }
    .insert::<User>()
    .set_raw(User::COLUMNS.updated_at, "now()", vec![])
    .on_conflict_do_update(
        ConflictTarget::columns_where(["email"], "deleted_at IS NULL"),
        ["name", "updated_at"],
    )
    .returning_entity(&pool)
    .await?;
// Also supports ConflictTarget::Any (DO NOTHING only) and ConflictTarget::constraint("uq_users_email")

// Batch insert (also supports .on_conflict_do_nothing / .on_conflict_do_update)
let pks = User::insert_many(vec![
    CreateUser { name: "a".into(), email: "a@b.com".into() },
    CreateUser { name: "b".into(), email: "b@b.com".into() },
])
.on_conflict_do_nothing(ConflictTarget::columns(["email"]))
.returning_pk(&pool)
.await?;  // Vec<i32>
```

**Notes on `ON CONFLICT` & `set_raw`:**
- `ConflictTarget::columns_where` / `ConflictTarget::ColumnsWhere` and `InsertBuilder::set_raw` only accept `&'static str` SQL templates so runtime strings cannot be interpolated into SQL.
- Every column in `on_conflict_do_update`'s `update_columns` must be present in the effective `INSERT` column list (`Creatable` columns plus any columns added via `.set_raw(...)`, validated at build time with `Error::InvalidQuery`): in PostgreSQL, `EXCLUDED` evaluates omitted columns to their column default or `NULL`, which would silently overwrite existing data.
- PostgreSQL rejects a single `INSERT ... ON CONFLICT DO UPDATE` statement that affects the same target row twice in one batch with SQLSTATE `21000` (`SqlState::CARDINALITY_VIOLATION` — *"cannot affect row a second time"*). Deduplicate input rows by the conflict key before calling `insert_many(...).on_conflict_do_update(...)` (`on_conflict_do_nothing` is unaffected).

### UPDATE

#### Query Builder Style

```rust
// Type-safe update - supports .set(), optional .set_if_some(), static raw SQL .set_raw(),
// and .execute() / .returning_all() (any Executor) or .returning_optional() (TransactionalExecutor only)
let updated_rows = User::update()
    .set(User::COLUMNS.name, "new_name".to_string())
    .set_if_some(User::COLUMNS.email, maybe_email)
    .set_raw(User::COLUMNS.updated_at, "now()", vec![])
    .filter(User::COLUMNS.id.eq(1))
    .returning_all(&pool)
    .await?;

// Single-row UPDATE ... RETURNING inside a transaction (rollback atomically on Err(Error::TooManyRows))
let mut conn = pool.get().await?;
let tx = conn.begin().await?;
let updated: Option<User> = User::update()
    .set(User::COLUMNS.name, "new_name".to_string())
    .filter(User::COLUMNS.id.eq(1))
    .returning_optional(&tx)
    .await?;
tx.commit().await?;
```

**Notes:**
- `UpdateBuilder` uses the type-state pattern to ensure you must call both `.set()` (or `.set_raw()`) and `.filter()` before `.execute()` / `.returning_*()`. `.set_if_some()` preserves the current `SET` typestate for ergonomic optional PATCH updates.
- `.returning_optional(&tx)` requires a `TransactionalExecutor` (`Transaction` or savepoint) so an unexpected `Err(Error::TooManyRows(n))` can be rolled back instead of silently committing multi-row changes under autocommit. Outside a transaction, use `.returning_all(&pool)`.
- `.set_raw()` accepts only trusted static `&'static str` templates (wrapped in parentheses; comments `--` / `/* ... */`, `;`, and unbalanced parentheses return `Error::InvalidQuery`). Pass dynamic values or keys (such as dynamic JSONB keys) as bound parameters in `values`.

#### Active Record Style

```rust
// Fetch entity, modify, then save
let mut user = User::fetch_one_by_pk(&1, &pool).await?;
user.name = "New Name".to_string();
user.email = "new@email.com".to_string();
user.update(&pool).await?;  // Updates all non-PK fields
```

### DELETE

```rust
// Type-safe delete - must have FILTER; supports .execute(), .returning_all() (any Executor),
// and .returning_optional(&tx) (TransactionalExecutor only)
let deleted_rows = User::delete()
    .filter(User::COLUMNS.id.eq(1))
    .returning_all(&pool)
    .await?;

// Or inside a transaction when asserting at most one deleted row:
let mut conn = pool.get().await?;
let tx = conn.begin().await?;
let deleted: Option<User> = User::delete()
    .filter(User::COLUMNS.id.eq(1))
    .returning_optional(&tx)
    .await?;
tx.commit().await?;
```

**Note:** `DeleteBuilder` uses the type-state pattern to ensure you must call `.filter()` before `.execute()` / `.returning_*()`. Like `UpdateBuilder`, `DeleteBuilder::returning_optional` requires a `TransactionalExecutor` (`Transaction` / savepoint); use `returning_all` outside a transaction.

## Transactions

```rust
let pool = PooledConnection::from_url("postgres://...")?;
let mut conn = pool.get().await?;

// Start transaction
let tx = conn.begin().await?;

// Execute operations within transaction
let pk = CreateUser { name: "test".into(), email: "a@b.com".into() }
    .insert::<User>()
    .returning_pk(&tx)
    .await?;

// Commit (or rollback on drop)
tx.commit().await?;
```

### Nested Transactions (Savepoints)

```rust
let mut conn = pool.get().await?;
let mut tx = conn.begin().await?;

// Create a named or auto-named savepoint (named savepoints are quoted as PG identifiers)
{
    let sp = tx.savepoint("optional_step").await?;
    // Operations inside the savepoint...
    // If a statement fails inside the savepoint, call rollback() (or drop it) rather than commit().
    // sp.commit().await?;   // releases the savepoint
    sp.rollback().await?;    // rolls back to the savepoint (also automatic on drop)
}

// Or use an auto-named savepoint via tx.transaction().await?
// Outer transaction remains active even if the savepoint rolled back
tx.commit().await?;
```

## Expression System

Build complex WHERE conditions with type-safe expressions:

```rust
// Comparison operators
User::COLUMNS.id.eq(1)           // id = $1
User::COLUMNS.id.ne(1)           // id != $1
User::COLUMNS.id.gt(10)          // id > $1
User::COLUMNS.id.gte(10)         // id >= $1
User::COLUMNS.id.lt(100)         // id < $1
User::COLUMNS.id.lte(100)        // id <= $1

// String operations (on Field<String> and Field<Option<String>>)
User::COLUMNS.name.like("John%")                         // "name" LIKE $1
User::COLUMNS.name.ilike("john%")                        // "name" ILIKE $1
User::COLUMNS.name.ilike_escaped(r"%100\%\_%", '\\')     // "name" ILIKE $1 ESCAPE $2
User::COLUMNS.name.ilike_contains("100%_real")           // escapes %, _, \ automatically

// Range & set operations
User::COLUMNS.id.between(1, 100)                         // "id" BETWEEN $1 AND $2
User::COLUMNS.id.in_list(vec![1, 2, 3])                  // "id" IN ($1, $2, $3) (empty vec -> FALSE)
User::COLUMNS.id.eq_any(vec![1, 2, 3])                   // "id" = ANY($1) (single array param)

// Composite tuple cursor comparisons (keyset pagination)
use conservator::{Expression, IntoValue, tuple2};
tuple2(User::COLUMNS.created_at, User::COLUMNS.id).lt((last_ts, last_id))
// ("created_at", "id") < ($1, $2)

// Parameterized raw SQL predicates (EXISTS subqueries, JSONB operators; static &'static str
// template only — pass dynamic keys/values via bound params; comments, semicolons, and unbalanced
// parentheses are rejected with Error::InvalidQuery; output is wrapped in parens)
Expression::raw(
    "\"spec\"->>{} IS DISTINCT FROM {}",
    vec!["archived".to_string().into_value(), "true".to_string().into_value()],
)

// Count & existence checks on SelectBuilder
// Note: count() and exists() ignore ORDER BY, LIMIT, and OFFSET.
// To check whether a next page exists, do NOT call `.offset(n).exists(&pool)` — fetch
// `page_size + 1` rows (`.limit(page_size + 1).all(&pool)`) or probe `.limit(1).offset(n).all(&pool)`.
let total: i64 = User::select().filter(User::COLUMNS.active.eq(true)).count(&pool).await?;
let any: bool = User::select().filter(User::COLUMNS.active.eq(true)).exists(&pool).await?;

// NULL checks (only for Option<T> fields)
User::COLUMNS.deleted_at.is_null()     // deleted_at IS NULL
User::COLUMNS.deleted_at.is_not_null() // deleted_at IS NOT NULL

// Logical operators
let expr = User::COLUMNS.id.eq(1) & User::COLUMNS.name.like("John%");  // AND
let expr = User::COLUMNS.id.eq(1) | User::COLUMNS.id.eq(2);            // OR

// Ordering
User::COLUMNS.id              // Default ascending (ASC)
User::COLUMNS.id.asc()        // Explicit ascending
User::COLUMNS.id.desc()       // Descending
```

## Supported Types

| Rust Type | PostgreSQL Type |
|-----------|-----------------|
| `i16`, `i32`, `i64` | `SMALLINT`, `INTEGER`, `BIGINT` |
| `f32`, `f64` | `REAL`, `DOUBLE PRECISION` |
| `bool` | `BOOLEAN` |
| `String` | `TEXT`, `VARCHAR` |
| `Vec<u8>` | `BYTEA` |
| `Vec<bool>`, `Vec<i16/i32/i64>`, `Vec<f32/f64>`, `Vec<String>`, `Vec<Uuid>` | `BOOL[]`, `INT2/4/8[]`, `FLOAT4/8[]`, `TEXT[]`, `UUID[]` |
| `uuid::Uuid` | `UUID` |
| `chrono::NaiveDate`, `NaiveTime`, `NaiveDateTime` | `DATE`, `TIME`, `TIMESTAMP` |
| `chrono::DateTime<Utc/Local/FixedOffset>` | `TIMESTAMPTZ` |
| `rust_decimal::Decimal` | `NUMERIC` |
| `serde_json::Value`, `conservator::Json<T>` | `JSON`, `JSONB` |
| `Option<T>` | Nullable columns |

### Error Classification

`conservator::Error` exposes PostgreSQL SQLSTATE and constraint helpers (`conservator::SqlState` is re-exported):

```rust
if let Err(err) = create_user.insert::<User>().execute(&pool).await {
    if err.is_unique_violation() && err.constraint_name() == Some("uq_users_email") {
        // Handle duplicate email (SQLSTATE 23505)
    } else if err.is_foreign_key_violation() || err.is_check_violation() {
        // Handle FK (23503) or CHECK (23514) violation; inspect err.sql_state() for others
    }
}
```

## Custom Types with `SqlType`

Extend conservator to support custom PostgreSQL types:

```rust
use conservator::SqlType;
use tokio_postgres::types::{Type, IsNull, private::BytesMut};

#[derive(Debug, Clone)]
pub struct MyCustomType { /* ... */ }

impl SqlType for MyCustomType {
    fn to_sql_value(&self, ty: &Type, out: &mut BytesMut) -> Result<IsNull, Box<dyn std::error::Error + Sync + Send>> {
        // Serialize to PostgreSQL format
        Ok(IsNull::No)
    }

    fn from_sql_value(ty: &Type, raw: &[u8]) -> Result<Self, Box<dyn std::error::Error + Sync + Send>> {
        // Deserialize from PostgreSQL format
        Ok(MyCustomType { /* ... */ })
    }

    fn accepts(ty: &Type) -> bool {
        // Check if this type is accepted
        true
    }
}

// Now use in your entities
#[derive(Debug, Domain)]
#[domain(table = "items")]
pub struct Item {
    #[domain(primary_key)]
    pub id: i32,
    pub custom_field: MyCustomType,
}
```

## Traits Overview

| Trait | Description | Derive Macro |
|-------|-------------|--------------|
| `Selectable` | Lightweight trait with `COLUMN_NAMES` and `from_row` | `#[derive(Selectable)]` |
| `Domain` | Full CRUD operations, inherits `Selectable` | `#[derive(Domain)]` |
| `OwnedDomain` | Typed owner column (`OWNER_COLUMN`) for generic code | `#[derive(Domain)]` + `#[domain(owner)]` |
| `SoftDeleteDomain` | Typed nullable soft-delete column (`SOFT_DELETE_COLUMN`) for generic code | `#[derive(Domain)]` + `#[domain(soft_delete)]` |
| `Creatable` | For INSERT data structures | `#[derive(Creatable)]` |
| `SqlType` | Custom type support for PostgreSQL | Manual impl |
| `Executor` | Database execution abstraction | Auto-implemented |

## Custom SQL with `#[sql]`

`#[sql]` supports six actions: `fetch`, `find`, `fetch_all`, `exists`, `execute`, and `scalar`.

```rust
use conservator::{TextEnum, sql};

#[derive(Debug, Clone, PartialEq, TextEnum)]
#[serde(rename_all = "snake_case")]
pub enum UserStatus {
    Active,
    Suspended,
}

impl UserService {
    #[sql(find)]
    pub async fn find_user(email: &str) -> Option<User> {
        "select * from users where email = :email"
    }

    #[sql(execute)]
    pub async fn set_status(id: i32, status: UserStatus) -> u64 {
        "update users set status = :status where id = :id"
    }

    #[sql(scalar)]
    pub async fn count_by_status(status: UserStatus) -> i64 {
        "select count(*) from users where status = :status"
    }

    #[sql(scalar)]
    pub async fn find_user_email(id: i32) -> Option<String> {
        "select email from users where id = :id"
    }
}
```

**Notes:**
- Use named parameters (`:email`) instead of positional `$1` placeholders (manual `$N` placeholders are rejected at compile time); repeated references reuse the same positional placeholder, prefix names like `:user` and `:user_id` do not collide, and PostgreSQL casts (`::type`), string literals, comments, numeric array slices (`[1:3]`), and `$` inside identifiers are preserved.
- `#[sql(execute)]` supports both `-> u64` (returns affected row count) and `-> ()`.
- `#[sql(scalar)]` returns a single scalar value (`-> T` or `-> Option<T>`, where `Option<T>` maps zero rows and SQL `NULL` to `None`, `-> T` returns `Error::RowNotFound` on zero rows, and both return `Error::TooManyRows` if multiple rows match).
- `#[derive(TextEnum)]` implements `SqlType`, `tokio_postgres::types::ToSql`, and `FromSql`, so derived enums can be passed directly as parameters to `#[sql]` functions and `Executor` queries.

## Native Migration System

Conservator includes a native migration system for database schema versioning:

```rust
use conservator::{Migration, Migrator, PooledConnection};

let pool = PooledConnection::from_url("postgres://user:pass@localhost:5432/dbname")?;
let mut conn = pool.get().await?;

// Define migrations in code
let mut migrator = Migrator::new();
migrator.add_migration(Migration::new(1, "create_users", "CREATE TABLE users (id SERIAL PRIMARY KEY, name TEXT)"));
migrator.add_migration(Migration::new(2, "add_email", "ALTER TABLE users ADD COLUMN email TEXT"));

// Run migrations
let report = migrator.run(&mut conn).await?;
println!("Applied {} migrations", report.applied.len());
```

Or load `<VERSION>_<DESCRIPTION>.sql` files from a directory at runtime:

```rust
use conservator::Migrator;

let migrator = Migrator::from_path("./migrations")?;
migrator.run(&mut conn).await?;
```

Each migration runs in its own transaction and is recorded in `_conservator_migrations` with the SHA-256 of its SQL; a later run fails with `MigrateError::ChecksumMismatch` if an applied file was edited. A run is not atomic as a whole: when a migration fails it is rolled back and the run stops, but the migrations before it stay committed. Migration SQL must not contain `BEGIN` / `COMMIT`. `from_path` rejects two files with the same version (`MigrateError::InvalidFilename`).

By default `run` holds a session-level advisory lock (`pg_advisory_lock`) for the whole run, so several instances starting at once apply each migration exactly once, one runner after the other. With `set_use_xact_advisory_lock(true)` the lock (`pg_advisory_xact_lock`) covers one transaction at a time instead:

- concurrent runners share the work, and each `MigrateReport` lists only what that runner applied; once `run` returns `Ok`, every migration is committed;
- the dirty-state and missing-source checks run only in the first transaction, so during a rolling deploy an instance with an older migration set may not notice versions a newer instance applies meanwhile;
- a `COMMIT` inside migration SQL would also release the lock early.

Both modes use the same lock key, so runners in different modes still exclude each other.

### Embedding migrations in the binary

`embed_migrations!` reads the directory at compile time, so the SQL ships inside the binary and nothing has to be copied next to it:

```rust
// Path is relative to the crate's CARGO_MANIFEST_DIR
let migrator = conservator::embed_migrations!("migrations");
migrator.run(&mut conn).await?;
```

- File selection matches `Migrator::from_path` (`<VERSION>_<DESCRIPTION>.sql`, sorted by version; other files, names without `_`, and `*.down.*` files are skipped), and the SHA-256 of each file is computed at compile time. Checksums are identical to the ones `from_path` records, so switching an existing database from `from_path` to `embed_migrations!` keeps validating.
- A missing directory, a version that is not an `i64`, or two files with the same version are compile errors.
- Editing an embedded file triggers a rebuild, but adding or removing a file does not: without a build script, adding a migration and running `cargo build` / `cargo run` **silently keeps using the previously embedded set** (clean builds in CI or Docker are not affected). Stable proc macros cannot track a directory (`proc_macro::tracked_path` is nightly-only), so, as with sqlx and diesel, add a `build.rs` next to `Cargo.toml`:

  ```rust
  // build.rs
  fn main() {
      println!("cargo:rerun-if-changed=migrations");
  }
  ```

## Using with PgBouncer (transaction pooling)

With `pool_mode = transaction`, PgBouncer lends a server connection to a client only for one transaction; each transaction, and each statement run outside a transaction, may use a different server connection. Conservator works behind it under these conditions.

**PgBouncer version and prepared statements.** Use PgBouncer ≥ 1.21 with `max_prepared_statements > 0`. `tokio-postgres` sends every parameterized query as a protocol-level named prepared statement (`Parse` / `Bind` / `Execute`), even with conservator's statement cache disabled, and PgBouncer only tracks those statements across server connections from 1.21 on.

**Statement cache capacity.** Keep conservator's per-connection cache below PgBouncer's limit: capacity ≤ `max_prepared_statements` × 0.75, for example `128` for `max_prepared_statements = 200`. The capacity is stored on each `PooledConnection` handle, so set it before cloning the handle; clones made earlier keep the old value.

```rust
use conservator::PooledConnection;

// pgbouncer.ini: pool_mode = transaction, max_prepared_statements = 200
let pool = PooledConnection::from_url("postgres://app:secret@pgbouncer:6432/app")?
    .with_statement_cache_capacity(128);

// Clone only after configuring: clones share the pool and copy the capacity
let worker_pool = pool.clone();
```

**Migrations.** The default session-level migration lock is taken and released by separate statements, which PgBouncer may send to different server connections, leaking the lock. (See [Native Migration System](#native-migration-system) for how the two lock modes differ over a whole run.) Either switch the migrator to transaction-scoped locks (`pg_advisory_xact_lock`, released by each migration transaction's `COMMIT` / `ROLLBACK`):

```rust
let mut migrator = conservator::embed_migrations!("migrations");
migrator.set_use_xact_advisory_lock(true);
migrator.run(&mut pool.get().await?).await?;
```

or run migrations over a direct connection to PostgreSQL that bypasses PgBouncer, keeping the default session lock:

```rust
// For example DATABASE_DIRECT_URL=postgres://app:secret@db:5432/app (PostgreSQL itself, not PgBouncer)
let direct = PooledConnection::from_url(&std::env::var("DATABASE_DIRECT_URL")?)?;
let mut conn = direct.get().await?;
conservator::embed_migrations!("migrations").run(&mut conn).await?;
```

**Session state is not kept between transactions.** Do not rely on:

- `SET` (use `SET LOCAL` inside a transaction instead);
- temporary tables;
- `WITH HOLD` cursors;
- session-level advisory locks (`pg_advisory_lock`; use `pg_advisory_xact_lock` inside a transaction);
- `LISTEN`.

For the same reason keep the default `RecyclingMethod::Fast` (or `Verified`): `RecyclingMethod::Clean` sends session-level reset statements on every checkout.

**`0A000` retry only outside transactions.** The automatic evict-and-retry for `cached plan must not change result type` (SQLSTATE `0A000`, typically after DDL) applies only to queries run outside a transaction. Inside a `Transaction`, conservator evicts the stale statement and returns the error, so retry the whole transaction.

## License

MIT
