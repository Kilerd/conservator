// Integration test entry point
// Explicitly specify paths for submodules in integration/ directory

#[path = "integration/crud.rs"]
mod crud;

#[path = "integration/migrate.rs"]
mod migrate;

#[path = "integration/sql_macro.rs"]
mod sql_macro;

#[path = "integration/executor_refs.rs"]
mod executor_refs;

#[path = "integration/query_functions.rs"]
mod query_functions;

#[path = "integration/vector_types_simple.rs"]
mod vector_types_simple;

#[path = "integration/text_enum.rs"]
mod text_enum;

#[path = "integration/row_lock_savepoint.rs"]
mod row_lock_savepoint;

#[path = "integration/tls.rs"]
mod tls;

#[path = "integration/statement_cache.rs"]
mod statement_cache;

#[path = "integration/upsert_types_errors.rs"]
mod upsert_types_errors;

#[path = "integration/dynamic_queries_partial_updates.rs"]
mod dynamic_queries_partial_updates;

#[path = "integration/joins.rs"]
mod joins;

#[path = "integration/pool_config.rs"]
mod pool_config;
