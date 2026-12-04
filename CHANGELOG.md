# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.0.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

### Added
- **`Connection::discard()`**: Takes a checked-out connection out of the pool for good instead of returning it (`deadpool`'s `Object::take`, then drop). The pool slot is free at once: `status().size` drops by one, the connection is never handed out again, and a later `get()` opens a new one. The session ends only once no reply is pending on it: with nothing in flight it is closed right away and PostgreSQL rolls back any open transaction; with a statement still awaiting its reply (such as an abandoned `COMMIT`), the socket stays open in the background until that reply arrives or the connection fails, and the server completes the statement, so a `COMMIT` that timed out may still be applied (its outcome is unknown, not rolled back) and the process may briefly hold more server connections than `max_size`. A `Transaction` borrowing the connection must be finished first (enforced by the borrow checker). Dropping a `Connection` keeps returning it to the pool as before.
- **Typed owner and soft-delete columns for generic code (`OwnedDomain`, `SoftDeleteDomain`)**: Two new traits with `Domain` as supertrait expose a column through the trait instead of the inherent `Entity::COLUMNS` constant (which generic code bounded by `D: Domain` cannot reach). `#[derive(Domain)]` implements `OwnedDomain` (`type Owner`, `const OWNER_COLUMN: Field<Self::Owner>`, and the instance accessor `fn owner(&self) -> &Self::Owner` for checking a new value's owner before a plain `insert`; it is not a guard for `save` / upserts, which match existing rows by key, see the `OwnedDomain` docs) for the field marked `#[domain(owner)]`, and `SoftDeleteDomain` (`type DeletedAt`, `const SOFT_DELETE_COLUMN: Field<Option<Self::DeletedAt>>`, `NULL` = live row) for the `Option<T>` field marked `#[domain(soft_delete)]`, so a generic `fn scoped<D: OwnedDomain + SoftDeleteDomain>(owner: D::Owner)` can add `D::OWNER_COLUMN.eq(owner)` and `D::SOFT_DELETE_COLUMN.is_null()` to any query. Duplicate markers, one field with both markers, and a soft-delete field that is not written as `Option<T>` or is the primary key are compile errors. Nothing is filtered automatically: the derived `find_by_pk` / `fetch_all` / `delete_by_pk` / `save` ignore both columns, `save()` updates by primary key only (no owner condition) and writes both columns back like any other column. Purely additive: `Domain`, the inherent `COLUMNS` constant, and entities without the new attributes are unchanged.
- **`PooledConnection::from_url_with_pool_config` and pool settings read-back**: `from_url_with_pool_config(url, PoolConfig, ManagerConfig)` parses and validates the URL exactly like `from_url` (same query parameters, TLS selection, and errors) and also sets the pool's `max_size`, wait/create/recycle `timeouts`, `queue_mode`, and `RecyclingMethod`, which `from_url` could not. New accessors read the effective settings back: `max_size()` (live, follows `pool().resize`), `timeouts()`, `recycling_method()`, and `manager_config()` (the last two return `None` only for `PooledConnection::from(pool)`, whose manager config `deadpool-postgres` does not expose; they also report `config.manager` from `from_config` / `from_config_with_tls`). `max_size = 0` is rejected with the new `Error::InvalidPoolConfig` instead of building a pool that never hands out a connection. `from_url` defaults are unchanged: `RecyclingMethod::Fast` and the `deadpool-postgres` default `max_size` (twice the number of logical CPUs).
- **`#[sql(scalar)]` action**: Execute custom SQL returning a single scalar value (`-> T`) or optional scalar value (`-> Option<T>`, returning `None` on zero rows or SQL `NULL`).
- **`#[sql(execute)] -> u64`**: Return the affected row count (`u64`) directly from `#[sql(execute)]` functions while retaining backward compatibility with `-> ()`.
- **`#[derive(TextEnum)]` `ToSql` / `FromSql` implementations**: Derived text enums can now be passed directly as query parameters in `Executor` methods and `#[sql]` functions, and read directly as scalar results.
- **`SelectBuilder` row-level locking**: Added `RowLockStrength` (`Update`, `NoKeyUpdate`, `Share`, `KeyShare`), `RowLockWait` (`Wait`, `NoWait`, `SkipLocked`), `.lock(strength, wait)`, `.lock_of(strength, wait, tables)`, `.for_update_of(tables)`, `.try_build()`, and convenience methods `.for_update()`, `.for_update_skip_locked()`, `.for_update_nowait()`, `.for_no_key_update()`, `.for_share()`, and `.for_key_share()` (defaulting to `OF <primary_table>` to avoid locking joined tables). Execution methods (`.one()`, `.all()`, `.optional()`) validate row-locking constraints via `.try_build()` and return `Error::InvalidQuery` on invalid combinations.
- **`Transaction` savepoints (nested transactions)**: Added `Transaction::transaction(&mut self)` (auto-named PostgreSQL `SAVEPOINT`), `Transaction::savepoint(&mut self, name)` (named `SAVEPOINT` with PostgreSQL identifier quoting), and `Transaction::inner_mut(&mut self)`.
- **TLS support via `tls-rustls` & `tls-rustls-ring` features**: Added opt-in `rustls` TLS support (`tokio-postgres-rustls` 0.14 with working `SCRAM-SHA-256-PLUS` `tls-server-end-point` channel binding, `rustls`, and `webpki-roots`), re-exporting `tokio_postgres_rustls::MakeRustlsConnect` (`0.14` type, where `MakeTlsConnect::Error = Infallible` and hostname validation occurs at connect time) when enabled. `tls-rustls` uses `aws-lc-rs` by default, while `tls-rustls-ring` provides an opt-in `ring` fallback (when both features are enabled, `aws-lc-rs` takes precedence and `ClientConfig` is always built via `builder_with_provider`). Enabling either feature is strictly additive: omitting `sslmode` continues to use `NoTls`.
- **URL `sslmode`, `sslrootcert`, `sslnegotiation`, `channel_binding`, & connection query parsing**: `PooledConnection::from_url` and `from_url_with_tls` parse IPv6 literal hosts (`[::1]`), `sslmode` (`disable`, `prefer`, `require`, `verify-ca`, `verify-full` with `libpq`-aligned verification semantics), `sslrootcert` (PEM CA file path, or `system` mapped to bundled Mozilla `webpki-roots` requiring/defaulting to `verify-full`; `verify-ca` requires an explicit PEM file path), `sslnegotiation` (`postgres` or `direct`, with `direct` falling back to standard `SSLRequest` negotiation and requiring `require`/`verify-ca`/`verify-full`), `channel_binding` (`disable`, `prefer`, `require` mapped to `Config::channel_binding` and explicitly forwarded into `tokio_postgres::Config`), `application_name`, `fallback_application_name`, `options`, `connect_timeout` (`0` disables timeout), `tcp_user_timeout`, `keepalives`, `keepalives_idle`, `keepalives_interval`, `keepalives_count` / `keepalives_retries`, `target_session_attrs` (`any`, `read-write`, `read-only`), `load_balance_hosts` (`disable`, `random`), `hostaddr`, query overrides for `user`/`password`/`dbname`/`port`, `gssencmode=disable`, and `sslsni=1`.
- **Custom TLS constructors & error variants**: Added `PooledConnection::from_config_with_tls`, `PooledConnection::from_url_with_tls`, `SslMode`, `Error::Tls`, `Error::InvalidQuery`, and `Error::RowNotFound`.
- **`Clone` and credential-safe `Debug` for pool/connection types**: `PooledConnection` now implements `Clone` and custom `Debug` (reporting pool status metrics only, never leaking connection URLs or passwords); `Connection` and `Transaction` also implement credential-safe `Debug`.
- **Bounded LRU statement cache, toggle, & flush API**: Added per-connection LRU prepared statement caching (default capacity `DEFAULT_STATEMENT_CACHE_CAPACITY = 256`, closing evicted statements on PostgreSQL), configurable via `with_statement_cache(bool)`, `set_statement_cache(bool)`, `statement_cache_enabled()`, `with_statement_cache_capacity(usize)`, `set_statement_cache_capacity(usize)`, `statement_cache_capacity()`, and `clear_statement_cache()` on `PooledConnection` (with per-connection/transaction/savepoint propagation on `Connection` / `Transaction`). Disabling caching prepares and closes each query immediately so server-side statements do not accumulate and DDL never hits stale plans (PgBouncer transaction pooling requires PgBouncer >= 1.21 with `max_prepared_statements > 0`, or session pooling).
- **Upsert (`ON CONFLICT`) & optional insert returns**: Added `ConflictTarget` (`Any`, `Columns`, `ColumnsWhere` with `&'static str` partial-index predicate, `Constraint`, plus ergonomic constructors `.any()`, `.columns(...)`, `.columns_where(...)`, `.constraint(...)`), `.on_conflict_do_nothing(...)`, and `.on_conflict_do_update(...)` (validating that `update_columns` is a subset of the `INSERT` columns so `EXCLUDED` defaults/`NULL` cannot overwrite omitted columns) on both `InsertBuilder` and `InsertManyBuilder`, plus `InsertBuilder::execute()`, `returning_pk_optional()`, and `returning_entity_optional()`.
- **Additional built-in types & strongly-typed `Json<T>`**: Added built-in `SqlType` support for `chrono::NaiveDate` (`DATE`), `chrono::NaiveTime` (`TIME`), `chrono::NaiveDateTime` (`TIMESTAMP`), `Vec<Uuid>` (`UUID[]`), and `Vec<bool>` (`BOOL[]`), plus `conservator::Json<T>` (implementing `SqlType`, `ToSql`, `FromSql`, `Deref`/`DerefMut`, `From<T>`, and transparent `serde::Serialize`/`Deserialize`) for strongly-typed `JSON`/`JSONB` columns.
- **`Error` SQLSTATE & constraint classification helpers**: Added `Error::sql_state()`, `Error::constraint_name()`, `Error::is_unique_violation()` (`23505`), `Error::is_foreign_key_violation()` (`23503`), and `Error::is_check_violation()` (`23514`), and re-exported `conservator::SqlState`.
- **Dynamic query expressions (`ILIKE`, `ANY`, `Expression::raw`, tuple cursors)**: Added `.ilike()`, `.ilike_escaped()`, `.ilike_contains()`, and `escape_like_pattern()` on `Field<String>` and `Field<Option<String>>`; `.eq_any()` (`= ANY($n)`) and `.eq_any_non_null()`; `Expression::raw()` (with lexer-aware automatic parameter renumbering for `{}`/`$?` or `$1..$N`, static `&'static str` templates, comment/parenthesis safety validation, and outer parentheses to preserve `AND`/`OR` precedence); `Expression::try_build()` / `try_build_with_offset()` / `try_build_qualified()`; and `tuple2` / `tuple3` composite row-value cursor comparisons (`("a", "b") < ($1, $2)`).
- **`SelectBuilder::count` & `exists`**: Added `SelectBuilder::count(&exec) -> Result<i64>` (handling `DISTINCT`/`DISTINCT ON`/`GROUP BY` via subquery wrap) and `SelectBuilder::exists(&exec) -> Result<bool>`.
- **Partial updates, raw column expressions, & `UPDATE`/`DELETE ... RETURNING`**: Added `UpdateBuilder::set_if_some()` (preserving `SET_CALLED` typestate for optional PATCH fields), `UpdateBuilder::set_raw()` (e.g., `"attempts" + 1`, `now()`, parameterized expressions), `UpdateBuilder::try_build()` & `DeleteBuilder::try_build()`, `TransactionalExecutor` + `returning_optional()` / `returning_all()` on both `UpdateBuilder` and `DeleteBuilder`, and `InsertBuilder::set_raw()` (supporting adding or overriding columns with auto-renumbered SQL expressions like `now()` or `CASE`, composable with `ON CONFLICT`).
- **Enhanced `SelectBuilder` JOINs, table aliases, `Field::eq_col`, & joined-table projections**:
  - Added type-safe column-to-column comparisons on `Field<T>` (`.eq_col()`, `.ne_col()`, `.gt_col()`, `.lt_col()`, `.gte_col()`, `.lte_col()` via `CompatibleField`, supporting `Field<T>`/`Field<Option<T>>` pairs while rejecting mismatched column types at compile time), backed by `Expression::ColumnComparison` / `Expression::column_comparison()`.
  - Added table alias helpers: `SelectBuilder::alias()`, `.join_as()` / `.left_join_as()` / `.right_join_as()`, Domain-typed `.join_table::<J>()` / `.left_join_table::<J>()` / `.right_join_table::<J>()` and `.join_table_as::<J>()` / `.left_join_table_as::<J>()` / `.right_join_table_as::<J>()`, `Field::aliased()` / `FieldInfo::aliased()`, and `<Entity>Columns::aliased()` (generated by `#[derive(Domain)]`) for ergonomic aliased JOINs and self-joins (with double-quoted identifiers so even PostgreSQL reserved keywords work safely).
  - Added `SelectColumn`, `Field::select_as()`, `FieldInfo::select_as()`, and `SelectBuilder::select_column()` / `.select_column_as()` / `.select_columns()` to project columns from both primary and joined tables into a `#[derive(Selectable)]` DTO via `.returning::<Dto>()` (validating identifier safety, duplicate output names, and `Returning::COLUMN_NAMES` coverage in `try_build()`).
  - Automatically table-qualifies `SELECT`, `ON`, `WHERE`, `GROUP BY`, `ORDER BY`, `DISTINCT ON`, `count()`, and `exists()` columns whenever a `JOIN` or primary table `.alias()` is present (eliminating PostgreSQL `column reference "..." is ambiguous` errors while keeping single-table unaliased SQL unchanged), and resolves unaliased primary-table fields and default `FOR UPDATE` targets to the primary table alias.
- **`embed_migrations!` macro**: `conservator::embed_migrations!("migrations")` scans the directory (relative to `CARGO_MANIFEST_DIR`) at compile time with the same `<VERSION>_<DESCRIPTION>.sql` rules as `Migrator::from_path`, sorts by version, and expands to a `Migrator` whose migrations embed their SQL (`include_str!`) and SHA-256 computed at compile time. Checksums match `Migrator::from_path` for the same files. Invalid versions, duplicate versions, and a missing directory are compile errors.
- **`Migrator::set_use_xact_advisory_lock` / `Migrator::use_xact_advisory_lock`**: Optionally takes the migration lock with `pg_advisory_xact_lock` inside each transaction (history setup and validation in one transaction, then one transaction per pending migration that re-checks whether a concurrent runner already applied it) instead of a session-level `pg_advisory_lock`, so migrations can run through transaction-pooling proxies such as PgBouncer.
- **Documentation — "Using with PgBouncer (transaction pooling)"**: README section covering the PgBouncer ≥ 1.21 / `max_prepared_statements` requirement, sizing `with_statement_cache_capacity`, migrating via `use_xact_advisory_lock` or a direct connection, unsupported session state, and the scope of the `0A000` retry.

### Changed
- **Breaking (build) — `tls-rustls` default crypto provider switched to `aws-lc-rs`**: The `tls-rustls` feature now uses `aws-lc-rs` instead of `ring` as its `rustls` crypto provider. Building with `tls-rustls` now compiles AWS-LC, which requires a C compiler; Windows x86-64 uses prebuilt NASM objects automatically, and NASM is only required on 32-bit x86 Windows or when `AWS_LC_SYS_PREBUILT_NASM=0` is set. Builds where AWS-LC is not an option, or that want a lighter build, can switch to the opt-in `tls-rustls-ring` feature instead; enabling both `tls-rustls` and `tls-rustls-ring` simultaneously prefers `aws-lc-rs` via `ClientConfig::builder_with_provider`. `conservator`'s own connectors never rely on rustls' process-default provider, but if the final binary enables both rustls providers, other crates that use `ClientConfig::builder()` need the application to install a default with `CryptoProvider::install_default()`.
- **Breaking — `FieldInfo` private alias field**: Added a private `alias: Option<&'static str>` field to `FieldInfo` (accessible via `FieldInfo::aliased()` and `FieldInfo::table_alias()`). Callers constructing `FieldInfo` via `FieldInfo::new(...)` or `Field::info()` are unaffected, while direct struct-literal construction (`FieldInfo { ... }`) must switch to `FieldInfo::new(...)`.
- **Breaking (behavior) — `SelectBuilder` JOIN SQL qualification & validation**: Queries with `JOIN` clauses or a primary `.alias()` now automatically emit table-/alias-qualified column references across `SELECT`, `ON`, `WHERE`, `GROUP BY`, `ORDER BY`, and `DISTINCT ON` (instead of unqualified `"col"`), and `try_build()` rejects empty/NUL table/column aliases and duplicate table/alias names in `FROM`/`JOIN` with `Error::InvalidQuery`. Single-table queries without JOINs or `.alias()` are unchanged. An unaliased field resolves to the alias of the single `FROM`/`JOIN` entry for its table, so the existing inline-alias form `join("projects p", on)` keeps working without `.aliased("p")` (columns render as `p."col"`).
- **Breaking (behavior) — repeated tables in a JOIN require explicit column aliases**: When a table appears more than once in `FROM`/`JOIN` (for example a self-join `Category::select().alias("c").left_join_table_as::<Category>("p", ...)`), an unaliased field of that table is ambiguous and `try_build()` / `count()` / `exists()` / execution methods return `Error::InvalidQuery` (unchecked `build()` panics) instead of silently resolving it to the primary table. Qualify every column of that table with `.aliased(...)`. An inline alias in the table string (`join("categories p", ...)`) is also rejected for such a table; use `join_as(...)`. Passing a table string that already contains an alias to `join_as` / `left_join_as` / `right_join_as` is rejected as well.
- **Breaking (behavior) — `SelectBuilder` checks alias names and row-lock targets**: `try_build()` / `count()` / `exists()` / execution methods now return `Error::InvalidQuery` when a `.aliased(...)` name or a `lock_of` / `for_update_of` target is not a table or alias in `FROM`/`JOIN` (compared exactly; an unquoted inline alias such as `join("projects P", ...)` is `p`). Tables are compared schema-aware (`app.users` and `audit.users` are distinct), inline aliases are recognized only in the `table alias` / `table AS alias` forms, and `join_as` now accepts other table expressions such as `projects *` or a subquery.
- **Breaking — `join` / `left_join` / `right_join` (and `*_as`) take `table: &'static str`**: The table name is spliced into the SQL verbatim, so it must now be a literal or constant rather than a runtime string (`String` / borrowed `&str`). Prefer the `Domain`-typed `join_table::<J>()` / `join_table_as::<J>()` family.
- **Breaking — `Operator` and `Expression` new variants & `#[non_exhaustive]`**: Added `Operator::ILike`, `Operator::ILikeEscape`, `Operator::EqAny`, `Expression::TupleComparison`, and `Expression::Raw`, and marked both `Operator` and `Expression` `#[non_exhaustive]` (future variants will no longer break exhaustive matches).
- **Breaking — `TransactionalExecutor` required for `UpdateBuilder::returning_optional` / `DeleteBuilder::returning_optional`**: `returning_optional` on `UpdateBuilder` and `DeleteBuilder` now requires a `TransactionalExecutor` (`Transaction`, `deadpool_postgres::Transaction`, or `tokio_postgres::Transaction`) at compile time so an unexpected `Error::TooManyRows` can be rolled back atomically instead of committing multi-row changes under autocommit. Outside a transaction, use `returning_all`.
- **Breaking (behavior) — unchecked `build()` panics on invalid raw SQL templates**: `Expression::build()` / `build_with_offset()` / `build_qualified()`, `SelectBuilder::build()`, `UpdateBuilder::build()`, and `DeleteBuilder::build()` now panic with a descriptive error if a static raw SQL template is invalid (placeholder mismatch, comments, semicolons, or unbalanced parentheses) instead of emitting an unrendered template; `try_build()` and all execution methods continue returning `Err(Error::InvalidQuery)`.
- **Breaking — new `Error` variants (`Error::Tls`, `Error::InvalidQuery`, `Error::RowNotFound`, `Error::InvalidPoolConfig`)**: Added `Error::Tls(String)`, `Error::InvalidQuery(String)`, `Error::RowNotFound`, and `Error::InvalidPoolConfig(String)`. Because `Error` is not `#[non_exhaustive]`, exhaustive `match` expressions on `conservator::Error` must be updated to handle these variants.
- **Breaking — `#[sql(execute)]` return types**: `#[sql(execute)]` now accepts only `-> u64` or `-> ()`; any other return type now fails at compile time.
- **Breaking — `#[sql]` attribute pass-through**: `#[sql]` now preserves outer attributes (such as `#[doc]`, `#[allow(...)]`, `#[cfg(...)]`, and tracing/instrumentation attributes) on the annotated function instead of stripping them.
- **Breaking (behavior) — consistent `query_scalar` / `#[sql(scalar)]` row-count errors**: All `Executor::query_scalar` implementations (including `Connection`, `Transaction`, `PooledConnection`, `deadpool_postgres`, and raw `tokio_postgres::Client` / `Transaction`, as well as `#[sql(scalar)] -> T`) now return `Error::TooManyRows(n)` on multiple rows (matching `#[sql(scalar)] -> Option<T>`) and `Error::RowNotFound` on zero rows, instead of `Error::Postgres`.
- **Breaking (behavior) — fail-closed TLS & URL validation**: `PooledConnection::from_config` returns `Err(Error::Tls)` on unknown future `deadpool_postgres::SslMode` variants instead of falling back to unverified TLS. `PooledConnection::from_url` maps `sslrootcert=system` to bundled Mozilla `webpki-roots` and requires (or defaults omitted `sslmode` to) `sslmode=verify-full` (rejecting weaker modes with `Error::UrlParse`), requires an explicit PEM `sslrootcert` path for `sslmode=verify-ca`, accepts `sslnegotiation=postgres|direct` (falling back to standard `SSLRequest` for `direct` and rejecting weak/omitted `sslmode`), maps common `libpq` parameters (`channel_binding`, `options`, `target_session_attrs`, `load_balance_hosts`, `keepalives*`, `tcp_user_timeout`, `hostaddr`, `fallback_application_name`, `user`/`password`/`dbname`/`port`, `gssencmode=disable`, `sslsni=1`), and explicitly rejects invalid values, non-lowercase query parameter keys (e.g. `SSLMODE` / `sslMode`), valid-in-`libpq` but unsupported parameters (e.g. `sslcert`, `sslkey`, `sslpassword`, `sslcrl`, `sslcrldir`, `host`, `passfile`, `service`), and unrecognized query parameters with distinct `Error::UrlParse` messages (matching `libpq`).
- **Breaking (behavior) — RFC 3986 URL percent-decoding for credentials, database name, & query parameters**: `PooledConnection::from_url` / `from_url_with_tls` now percent-decode `username`, `password`, `dbname`, and query parameter names/values per RFC 3986 (preserving `+` literally rather than converting it to a space, and rejecting malformed escapes, NUL bytes, or invalid UTF-8 without leaking credential values). **Migration note:** Existing connection URLs whose password, username, or database name contains a literal `%` must percent-encode it as `%25` (and query parameter values expecting spaces should use `%20` instead of `+`).
- **Breaking (behavior) — `#[sql]` rejects manual `$N` positional placeholders**: Writing standalone `$1`, `$2`, ... outside SQL literals, identifiers, and comments in `#[sql]` now fails at compile time instead of failing at runtime.
- **Prepared statement caching (`prepare_cached`), per-connection LRU locking, & locale-independent DDL `0A000` recovery**: `Connection` and `Transaction` `Executor` implementations now use bounded per-connection LRU `prepare_cached` by default (using monotonic connection IDs and per-connection locks with zero SQL string allocation on cache hits; `PooledConnection` direct `Executor` calls acquire a shared `RwLock` read lock in `get()`), automatically evicting and retrying once on SQLSTATE `0A000` (`DbError::routine() == Some("RevalidateCachedQuery")`, independent of `lc_messages`) outside a transaction, and evicting without retrying inside a transaction. Raw `deadpool_postgres::Client` and `deadpool_postgres::Transaction` `Executor` implementations always use `prepare_cached` with no toggle or LRU bound.
- **Parameterized `SelectBuilder` `LIMIT` / `OFFSET`**: `SelectBuilder` now emits `LIMIT $n` and `OFFSET $m` as bound `BIGINT` (`i64`) parameters instead of inline literals so paginated queries reuse a single prepared statement.
- **Breaking (behavior) — `Migrator::from_path` rejects duplicate versions**: Two files that resolve to the same version (for example `0001_a.sql` and `01_b.sql`) now return `MigrateError::InvalidFilename` naming both files, matching `embed_migrations!`, instead of loading both and failing on the history table's primary key partway through a run.
- **Breaking (behavior) — stricter, order-independent `from_url` query parsing**: A query parameter without `=` (e.g. `?user` or `?password`) now returns `Error::UrlParse` like `libpq`, instead of being treated as an empty value that silently cleared the URL's credentials. `fallback_application_name` now applies whenever `application_name` ends up absent or empty, regardless of parameter order (an empty `fallback_application_name=` clears an earlier one). `ssl`, `min_protocol_version`, and `max_protocol_version` are now reported as valid-in-`libpq`-but-unsupported instead of unrecognized.

### Fixed
- **`from_url` with `hostaddr` but no host**: A URL such as `postgres:///db?hostaddr=10.0.0.5` now connects to that address without SNI, as `libpq` does, instead of building a configuration that failed on every connection with a host/hostaddr count mismatch. Like `libpq`, `sslmode=verify-full` (including the default from `sslrootcert=system`) is rejected with `Error::UrlParse` in this case, because there is no host name to verify.
- **Percent-encoded URL hosts**: The URL host is now percent-decoded, so `postgresql://%2Fvar%2Frun%2Fpostgresql/db` connects through the Unix socket directory `/var/run/postgresql` instead of attempting a DNS lookup of the encoded string. Unix socket hosts need `sslmode=disable` or `prefer` (or no `sslmode`): PostgreSQL never offers TLS on sockets, so `require` / `verify-*` fail to connect, which is stricter than `libpq` (it ignores `sslmode` for sockets).
- **IPv6 literal host URLs (`[::1]`)**: `PooledConnection::from_url` / `from_url_with_tls` now strip square brackets from IPv6 literal hosts before passing them to `tokio-postgres`.
- **Empty `Field::in_list(vec![])`**: Emits a valid constant-false predicate (`FALSE`) instead of syntactically invalid PostgreSQL `IN ()`.
- **`deadpool-postgres` `Config` field forwarding**: `PooledConnection::from_config` / `from_config_with_tls` (and `from_url` / `from_url_with_tls`) now forward `channel_binding`, `target_session_attrs`, and `load_balance_hosts` into `tokio_postgres::Config`, working around `deadpool-postgres` 0.14.x omitting those fields in `Config::get_pg_config()`.
- **`deadpool-postgres` 0.14.2 compatibility**: Removed direct `deadpool = "0.12"` dependency and switched `Error::CreatePool` to `deadpool_postgres::CreatePoolError`, eliminating version conflicts when downstream crates resolve `deadpool-postgres` 0.14.2 (which depends on `deadpool` 0.13).
- **`#[sql]` named parameter parser**: Replaced regex/string replacement with a single-pass lexical scanner that assigns deterministic parameter indices, reuses placeholders for repeated parameters, prevents prefix collisions (e.g., `:user` vs `:user_id`), handles parameters at the start of SQL strings, preserves colons inside string literals, quoted identifiers, comments, dollar-quoted strings, numeric array slices (`[1:3]`), and PostgreSQL `::` type casts, ignores `$` inside SQL identifiers (e.g., `a$b$c`, `col$1`), and rejects manual positional `$N` placeholders at compile time.
- **Row-lock identifier quoting & validation**: Unified explicit `lock_of` / `for_update_of` case-sensitive validation with its double-quoted SQL output, preserved `OF <primary_table>` fallback in unchecked `SelectBuilder::build()` when given an empty `OF` list (while `try_build()` / execution return `Error::InvalidQuery`), and updated primary/join relation extraction to handle double-quoted identifiers containing spaces, dots, or escaped `""` quotes.
- **Formatting & CI snapshots**: Fixed `rustfmt` diffs in `TextEnum` macro/test files and refreshed `trybuild` compile-fail `.stderr` snapshots for current stable `rustc` diagnostics.

## [0.2.0] - 2025-12-24

### Added

#### Core Features
- **Selectable trait**: Lightweight projection type for custom return types with `.returning()`
  - `#[derive(Selectable)]` macro automatically generates `Selectable` and `sqlx::FromRow` implementations
  - Allows returning custom projection types in SELECT queries, not just full Domain entities

- **Simplified order_by API**: More intuitive sorting methods
  - `.order_by(field)` - default ascending order
  - `.order_by(field.asc())` - explicit ascending order
  - `.order_by(field.desc())` - explicit descending order
  - Replaces the previous `.order_by(field, Order::Asc)` syntax

- **Complete expression system**: Type-safe SQL WHERE clause building
  - All common operators: `eq`, `ne`, `gt`, `lt`, `gte`, `lte`
  - Range operations: `between`, `in_list`, `like`
  - NULL checks: `is_null`, `is_not_null` (for `Option<T>` fields)
  - Logical combinations: `.and()`, `.or()`, `&`, `|`
  - Nested expressions support

- **Batch insert operations**: `insert_many()` method
  - Supports inserting multiple records in a single operation
  - Supports `returning_pk()` and `returning_entity()`

- **Active Record style updates**: `entity.update(&db)` method
  - Allows fetching an entity, modifying it, and saving directly
  - Automatically updates all non-primary-key fields

- **Extended data type support**: Enhanced `Value` enum
  - `chrono` time types: `NaiveDate`, `NaiveTime`, `NaiveDateTime`, `DateTime<Utc>`, `DateTime<FixedOffset>`
  - `BigDecimal` for precise numeric types
  - `UUID` type support
  - `JSON/JSONB` types (serde_json::Value)
  - `Option<T>` type support

#### Query Builders
- **SelectBuilder**: Type-safe SELECT query builder
  - `.filter()` - WHERE conditions
  - `.order_by()` - sorting (supports multiple fields)
  - `.limit()` / `.offset()` - pagination
  - `.group_by()` - grouping
  - `.returning()` - custom return types
  - `.one()`, `.optional()`, `.all()` - execution methods

- **InsertBuilder**: Single insert builder
  - `.returning_pk()` - returns primary key
  - `.returning_entity()` - returns complete entity

- **InsertManyBuilder**: Batch insert builder
  - `.returning_pk()` - returns list of primary keys
  - `.returning_entity()` - returns list of entities

- **UpdateBuilder**: Type-safe UPDATE builder
  - Uses typestate pattern to ensure both `.set()` and `.filter()` must be called
  - Prevents accidental updates of all rows

- **DeleteBuilder**: Type-safe DELETE builder
  - Uses typestate pattern to ensure `.filter()` must be called
  - Prevents accidental deletion of all rows

#### Testing
- **Integration tests**: Complete test suite using testcontainers-rs
  - 69 integration test cases
  - Covers all CRUD operations
  - Covers all expression operators
  - Covers complex query scenarios
  - Covers transaction operations
  - Supports parallel execution (each test uses an isolated database)

#### CI/CD
- **GitHub Actions**: Complete CI workflow
  - Code checks (clippy, fmt)
  - Unit tests
  - Documentation tests
  - Integration tests
  - Compile-time tests

### Changed
- **Domain trait**: Now automatically implements `Selectable` and `sqlx::FromRow`
  - No longer requires separate `#[derive(FromRow)]`
  - `Domain` inherits from `Selectable`

- **Expression building**: All field methods now return `Expression` type
  - More unified API
  - Better type safety

- **Code organization**: Moved `Value` enum and `IntoValue` trait to separate `value.rs` module

### Fixed

- Fixed `Domain::update()` method signature to use `&self` instead of `Self`
- Fixed all clippy warnings
- Fixed code formatting issues

### Documentation

- Updated README.md with examples for all new features
- Created `integration-testcase.md` documenting all test cases
- All code examples verified and runnable

### Internal

- Improved macro-generated code quality
- Optimized type constraints and error messages
- Added `Default` implementations to `DeleteBuilder` and `UpdateBuilder`

## [0.1.7] - Previous Version

Previous versions are not documented in this changelog.

---

[0.2.0]: https://github.com/kilerd/conservator/compare/v0.1.7...v0.2.0
