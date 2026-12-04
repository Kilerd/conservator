//! Database Migration System
//!
//! A lightweight migration system for PostgreSQL, built with conservator's own ORM.
//!
//! # Example
//!
//! ```no_run
//! use conservator::{PooledConnection, Migrator};
//!
//! # async fn example() -> Result<(), Box<dyn std::error::Error>> {
//! let pool = PooledConnection::from_url("postgres://user:pass@localhost/db")?;
//! let mut conn = pool.get().await?;
//!
//! // Run migrations from ./migrations directory
//! Migrator::from_path("./migrations")?
//!     .run(&mut conn)
//!     .await?;
//! # Ok(())
//! # }
//! ```
//!
//! To ship the SQL inside the binary instead of reading it at runtime, build the migrator with
//! [`embed_migrations!`](crate::embed_migrations).

use crate::{Connection, Creatable, Domain, Error, Executor, IntoValue, Transaction, Value};
use conservator_macro::{Creatable as DeriveCreatable, Domain as DeriveDomain};
use sha2::{Digest, Sha256};
use std::fs;
use std::path::Path;

// ============================================================================
// MigrationRecord - Using conservator's own ORM with #[derive(Domain)]!
// ============================================================================

/// Internal: Migration record stored in database
///
/// This is a showcase of conservator's ORM - we eat our own dog food!
#[derive(Debug, DeriveDomain)]
#[domain(table = "_conservator_migrations")]
#[allow(dead_code)]
struct MigrationRecord {
    #[domain(primary_key)]
    version: i64,
    description: String,
    checksum: Vec<u8>,
    success: bool,
    execution_time_ms: Option<i64>,
}

/// For inserting new migration records
#[derive(Debug, DeriveCreatable)]
struct CreateMigrationRecord {
    version: i64,
    description: String,
    checksum: Vec<u8>,
    success: bool,
}

// ============================================================================
// Public API
// ============================================================================

/// A single database migration
#[derive(Debug, Clone)]
pub struct Migration {
    /// Version number (extracted from filename)
    pub version: i64,
    /// Description (extracted from filename)
    pub description: String,
    /// SQL content
    pub sql: String,
    /// SHA256 checksum of SQL content
    pub checksum: Vec<u8>,
}

impl Migration {
    /// Create a new migration
    pub fn new(version: i64, description: impl Into<String>, sql: impl Into<String>) -> Self {
        let sql = sql.into();
        let checksum = Sha256::digest(sql.as_bytes()).to_vec();
        Self {
            version,
            description: description.into(),
            sql,
            checksum,
        }
    }
}

/// A migration embedded at compile time by [`embed_migrations!`](crate::embed_migrations).
///
/// Implementation detail of the macro expansion, reachable only through `conservator::__private`.
/// It is not part of the public API and may change in any release; use [`Migration::new`] for
/// programmatic migrations.
#[derive(Debug, Clone, Copy)]
pub struct EmbeddedMigration {
    pub version: i64,
    pub description: &'static str,
    pub sql: &'static str,
    /// SHA-256 of `sql`, computed by the macro.
    pub checksum: [u8; 32],
}

/// Applied migration record from database
#[derive(Debug)]
pub struct AppliedMigration {
    pub version: i64,
    pub checksum: Vec<u8>,
}

/// Migration error types
#[derive(Debug, thiserror::Error)]
pub enum MigrateError {
    #[error("Failed to read migration directory: {0}")]
    ReadDir(#[from] std::io::Error),

    #[error("Invalid migration filename: {0}")]
    InvalidFilename(String),

    #[error("Database error: {0}")]
    Database(#[from] Error),

    #[error("Migration {0} checksum mismatch - migration file was modified after being applied")]
    ChecksumMismatch(i64),

    #[error(
        "Migration {0} is in dirty state - previous migration failed, manual intervention required"
    )]
    Dirty(i64),

    #[error("Migration {0} was applied but is missing from source")]
    MissingSource(i64),
}

/// Fixed advisory lock key shared by every migrator.
const MIGRATION_LOCK_ID: i64 = 0x3d32ad9e * 0x636f6e73; // "conservator" hash

/// Database migrator
///
/// # Examples
///
/// Migrations defined in code, loaded from a directory at runtime, or embedded at compile time:
///
/// ```no_run
/// use conservator::{Migration, Migrator, PooledConnection};
///
/// # async fn example() -> Result<(), Box<dyn std::error::Error>> {
/// let pool = PooledConnection::from_url("postgres://user:pass@localhost:5432/dbname")?;
/// let mut conn = pool.get().await?;
///
/// let mut migrator = Migrator::new();
/// migrator.add_migration(Migration::new(1, "create_users", "CREATE TABLE users (id SERIAL PRIMARY KEY, name TEXT)"));
/// migrator.add_migration(Migration::new(2, "add_email", "ALTER TABLE users ADD COLUMN email TEXT"));
/// let report = migrator.run(&mut conn).await?;
/// println!("Applied {} migrations", report.applied.len());
///
/// Migrator::from_path("./migrations")?.run(&mut conn).await?;
///
/// // Path relative to the crate's CARGO_MANIFEST_DIR (usually "migrations")
/// conservator::embed_migrations!("tests/migrations").run(&mut conn).await?;
/// # Ok(())
/// # }
/// ```
///
/// # Transactions and locking
///
/// - Each migration runs in its own transaction, in both lock modes. A run is not atomic as a
///   whole: if a migration fails, it is rolled back and the run stops, but the migrations before
///   it stay committed.
/// - The default session-level lock (`pg_advisory_lock`) is held for the whole run, so a
///   concurrent runner waits until this one has finished. With
///   [`Self::set_use_xact_advisory_lock`] the lock only covers one transaction at a time, so
///   concurrent runners share the work: each [`MigrateReport`] lists only the migrations that
///   runner applied, but once `run` returns `Ok`, every migration is committed.
/// - In transaction-lock mode, the dirty-state and missing-source checks run only in the first
///   transaction. During a rolling deploy, an instance with an older migration set may therefore
///   not notice versions that a newer instance applies while it is running.
/// - Migration SQL must not contain `BEGIN` / `COMMIT`. In transaction-lock mode a `COMMIT` would
///   also release the lock early.
/// - Both modes use the same lock key, so runners in different modes still exclude each other.
#[derive(Debug)]
pub struct Migrator {
    migrations: Vec<Migration>,
    /// Whether to use advisory locks (default: true)
    pub locking: bool,
    /// Whether to ignore missing migrations in source (default: false)
    pub ignore_missing: bool,
    /// Whether to take the advisory lock per transaction (`pg_advisory_xact_lock`) instead of
    /// holding a session-level lock for the whole run (default: false). See
    /// [`Self::set_use_xact_advisory_lock`].
    pub use_xact_advisory_lock: bool,
}

impl Migrator {
    /// Create a new migrator with no migrations
    pub fn new() -> Self {
        Self {
            migrations: Vec::new(),
            locking: true,
            ignore_missing: false,
            use_xact_advisory_lock: false,
        }
    }

    /// Build a migrator from migrations embedded by
    /// [`embed_migrations!`](crate::embed_migrations).
    fn from_embedded(embedded: &[EmbeddedMigration]) -> Self {
        let mut migrations: Vec<Migration> = embedded
            .iter()
            .map(|m| {
                debug_assert_eq!(
                    Sha256::digest(m.sql.as_bytes()).as_slice(),
                    m.checksum.as_slice(),
                    "embedded checksum of migration {} does not match its SQL",
                    m.version
                );
                Migration {
                    version: m.version,
                    description: m.description.to_string(),
                    sql: m.sql.to_string(),
                    checksum: m.checksum.to_vec(),
                }
            })
            .collect();
        migrations.sort_by_key(|m| m.version);

        Self {
            migrations,
            ..Self::new()
        }
    }

    /// Load migrations from a directory
    ///
    /// Reads all files matching `<VERSION>_<DESCRIPTION>.sql` pattern.
    ///
    /// # Example
    ///
    /// ```no_run
    /// use conservator::Migrator;
    ///
    /// let migrator = Migrator::from_path("./migrations")?;
    /// # Ok::<(), Box<dyn std::error::Error>>(())
    /// ```
    pub fn from_path<P: AsRef<Path>>(path: P) -> Result<Self, MigrateError> {
        let path = path.as_ref();
        let mut migrations = Vec::new();
        let mut file_names: std::collections::HashMap<i64, String> =
            std::collections::HashMap::new();

        for entry in fs::read_dir(path)? {
            let entry = entry?;
            let file_path = entry.path();

            // Skip non-files
            if !file_path.is_file() {
                continue;
            }

            let file_name = match file_path.file_name().and_then(|n| n.to_str()) {
                Some(name) => name,
                None => continue,
            };

            // Skip non-SQL files
            if !file_name.ends_with(".sql") {
                continue;
            }

            // Skip down migrations (for future undo support)
            if file_name.contains(".down.") {
                continue;
            }

            // Parse filename: <VERSION>_<DESCRIPTION>.sql
            let parts: Vec<&str> = file_name.splitn(2, '_').collect();
            if parts.len() != 2 {
                continue; // Skip files that don't match pattern
            }

            let version: i64 = parts[0].parse().map_err(|_| {
                MigrateError::InvalidFilename(format!(
                    "cannot parse version from '{}', expected format: <VERSION>_<DESCRIPTION>.sql",
                    file_name
                ))
            })?;

            let description = parts[1]
                .trim_end_matches(".sql")
                .trim_end_matches(".up")
                .replace('_', " ");

            if let Some(previous) = file_names.insert(version, file_name.to_string()) {
                return Err(MigrateError::InvalidFilename(format!(
                    "duplicate migration version {version}: '{previous}' and '{file_name}'"
                )));
            }

            let sql = fs::read_to_string(&file_path)?;
            migrations.push(Migration::new(version, description, sql));
        }

        // Sort by version
        migrations.sort_by_key(|m| m.version);

        Ok(Self {
            migrations,
            ..Self::new()
        })
    }

    /// Add a migration programmatically
    pub fn add_migration(&mut self, migration: Migration) -> &mut Self {
        self.migrations.push(migration);
        self.migrations.sort_by_key(|m| m.version);
        self
    }

    /// Set whether to use advisory locks
    pub fn set_locking(&mut self, locking: bool) -> &mut Self {
        self.locking = locking;
        self
    }

    /// Set whether to ignore missing migrations in source
    pub fn set_ignore_missing(&mut self, ignore: bool) -> &mut Self {
        self.ignore_missing = ignore;
        self
    }

    /// Take the migration advisory lock inside each migration transaction
    /// (`pg_advisory_xact_lock`) instead of holding a session-level lock (`pg_advisory_lock`)
    /// for the whole run.
    ///
    /// The session-level lock is taken and released by separate statements outside any
    /// transaction. Behind a transaction-pooling proxy such as PgBouncer
    /// (`pool_mode = transaction`) those statements can run on different server connections,
    /// so the unlock misses and the lock leaks. With this option every step runs in a
    /// transaction that first takes `pg_advisory_xact_lock`, and PostgreSQL releases the lock at
    /// `COMMIT` / `ROLLBACK`: one transaction creates the history table and validates applied
    /// migrations, then each pending migration is applied in its own transaction after
    /// re-checking that a concurrent runner has not applied it in the meantime.
    ///
    /// Has no effect when [`Self::set_locking`] is `false`. See
    /// [Transactions and locking](Self#transactions-and-locking) for how the two modes differ
    /// across a whole run.
    ///
    /// # Example
    ///
    /// Behind PgBouncer, either use transaction-scoped locks or migrate over a direct connection
    /// that bypasses PgBouncer and keeps the default session lock:
    ///
    /// ```no_run
    /// use conservator::{Migrator, PooledConnection};
    ///
    /// # async fn example() -> Result<(), Box<dyn std::error::Error>> {
    /// // pgbouncer.ini: pool_mode = transaction, max_prepared_statements = 200
    /// let pool = PooledConnection::from_url("postgres://app:secret@pgbouncer:6432/app")?
    ///     .with_statement_cache_capacity(128);
    /// let worker_pool = pool.clone();
    ///
    /// let mut migrator = conservator::embed_migrations!("tests/migrations");
    /// migrator.set_use_xact_advisory_lock(true);
    /// migrator.run(&mut pool.get().await?).await?;
    ///
    /// // Or: a direct connection to PostgreSQL itself
    /// let direct = PooledConnection::from_url(&std::env::var("DATABASE_DIRECT_URL")?)?;
    /// let mut conn = direct.get().await?;
    /// Migrator::from_path("./migrations")?.run(&mut conn).await?;
    /// # drop(worker_pool);
    /// # Ok(())
    /// # }
    /// ```
    pub fn set_use_xact_advisory_lock(&mut self, enabled: bool) -> &mut Self {
        self.use_xact_advisory_lock = enabled;
        self
    }

    /// Get all migrations
    pub fn migrations(&self) -> &[Migration] {
        &self.migrations
    }

    /// Run all pending migrations
    ///
    /// This will:
    /// 1. Acquire an advisory lock (if enabled)
    /// 2. Create the migrations table if needed
    /// 3. Check for dirty state
    /// 4. Validate checksums of applied migrations
    /// 5. Apply pending migrations in a transaction
    /// 6. Release the lock
    ///
    /// With [`Self::set_use_xact_advisory_lock`], the lock is taken inside each transaction
    /// instead and released by its `COMMIT` / `ROLLBACK`.
    pub async fn run(&self, conn: &mut Connection) -> Result<MigrateReport, MigrateError> {
        if self.locking && self.use_xact_advisory_lock {
            return self.run_with_xact_lock(conn).await;
        }

        let mut report = MigrateReport::default();

        // Acquire lock
        if self.locking {
            self.lock(conn).await?;
        }

        let result = self.run_internal(conn, &mut report).await;

        // Always release lock
        if self.locking {
            let _ = self.unlock(conn).await;
        }

        result?;
        Ok(report)
    }

    async fn run_internal(
        &self,
        conn: &mut Connection,
        report: &mut MigrateReport,
    ) -> Result<(), MigrateError> {
        // Ensure migrations table exists
        Self::ensure_migrations_table(&*conn).await?;

        let applied_map = self.load_applied(&*conn).await?;

        // Apply pending migrations
        for migration in &self.migrations {
            if let Some(applied_checksum) = applied_map.get(&migration.version) {
                // Already applied - verify checksum
                if *applied_checksum != migration.checksum {
                    return Err(MigrateError::ChecksumMismatch(migration.version));
                }
                report.skipped += 1;
            } else {
                // Apply migration
                let duration = self.apply_migration(conn, migration).await?;
                report.applied.push(AppliedInfo {
                    version: migration.version,
                    description: migration.description.clone(),
                    duration,
                });
            }
        }

        Ok(())
    }

    /// Run with `pg_advisory_xact_lock` taken at the start of every transaction (see
    /// [`Self::set_use_xact_advisory_lock`]).
    async fn run_with_xact_lock(
        &self,
        conn: &mut Connection,
    ) -> Result<MigrateReport, MigrateError> {
        let mut report = MigrateReport::default();

        let applied_map = {
            let tx = conn.begin().await?;
            Self::lock_xact(&tx).await?;
            Self::ensure_migrations_table(&tx).await?;
            let applied_map = self.load_applied(&tx).await?;
            tx.commit().await?;
            applied_map
        };

        for migration in &self.migrations {
            if let Some(applied_checksum) = applied_map.get(&migration.version) {
                if *applied_checksum != migration.checksum {
                    return Err(MigrateError::ChecksumMismatch(migration.version));
                }
                report.skipped += 1;
                continue;
            }

            let start = std::time::Instant::now();
            let tx = conn.begin().await?;
            Self::lock_xact(&tx).await?;

            // Another runner may have applied this version while we waited for the lock.
            let existing = MigrationRecord::select()
                .filter(MigrationRecord::COLUMNS.version.eq(migration.version))
                .optional(&tx)
                .await?;
            match existing {
                Some(record) if !record.success => {
                    return Err(MigrateError::Dirty(record.version));
                }
                Some(record) => {
                    if record.checksum != migration.checksum {
                        return Err(MigrateError::ChecksumMismatch(migration.version));
                    }
                    tx.commit().await?;
                    report.skipped += 1;
                }
                None => {
                    Self::apply_in_transaction(&tx, migration, start).await?;
                    tx.commit().await?;
                    report.applied.push(AppliedInfo {
                        version: migration.version,
                        description: migration.description.clone(),
                        duration: start.elapsed(),
                    });
                }
            }
        }

        Ok(report)
    }

    /// Reject a dirty history, load the checksums of applied migrations, and (unless
    /// `ignore_missing` is set) reject applied versions that are missing from the source.
    async fn load_applied<E: Executor>(
        &self,
        executor: &E,
    ) -> Result<std::collections::HashMap<i64, Vec<u8>>, MigrateError> {
        // Check for dirty state using ORM
        let dirty = MigrationRecord::select()
            .filter(MigrationRecord::COLUMNS.success.eq(false))
            .order_by(MigrationRecord::COLUMNS.version)
            .limit(1)
            .optional(executor)
            .await?;

        if let Some(dirty_record) = dirty {
            return Err(MigrateError::Dirty(dirty_record.version));
        }

        // Get applied migrations using ORM
        let applied_records: Vec<MigrationRecord> = MigrationRecord::select()
            .filter(MigrationRecord::COLUMNS.success.eq(true))
            .order_by(MigrationRecord::COLUMNS.version)
            .all(executor)
            .await?;

        let applied_map: std::collections::HashMap<i64, Vec<u8>> = applied_records
            .into_iter()
            .map(|r| (r.version, r.checksum))
            .collect();

        // Validate checksums and check for missing
        if !self.ignore_missing {
            let source_versions: std::collections::HashSet<i64> =
                self.migrations.iter().map(|m| m.version).collect();
            for version in applied_map.keys() {
                if !source_versions.contains(version) {
                    return Err(MigrateError::MissingSource(*version));
                }
            }
        }

        Ok(applied_map)
    }

    async fn ensure_migrations_table<E: Executor>(executor: &E) -> Result<(), MigrateError> {
        executor
            .execute(
                r#"
            CREATE TABLE IF NOT EXISTS _conservator_migrations (
                version BIGINT PRIMARY KEY,
                description TEXT NOT NULL,
                checksum BYTEA NOT NULL,
                success BOOLEAN NOT NULL DEFAULT TRUE,
                applied_at TIMESTAMPTZ NOT NULL DEFAULT now(),
                execution_time_ms BIGINT
            )
            "#,
                &[],
            )
            .await?;

        Ok(())
    }

    async fn apply_migration(
        &self,
        conn: &mut Connection,
        migration: &Migration,
    ) -> Result<std::time::Duration, MigrateError> {
        let start = std::time::Instant::now();

        // Start transaction
        let tx = conn.begin().await?;
        Self::apply_in_transaction(&tx, migration, start).await?;
        tx.commit().await?;

        Ok(start.elapsed())
    }

    /// Record `migration` as dirty, run its SQL, and mark it successful inside `tx`.
    async fn apply_in_transaction(
        tx: &Transaction<'_>,
        migration: &Migration,
        start: std::time::Instant,
    ) -> Result<(), MigrateError> {
        // Insert migration record as dirty (success=FALSE) using Creatable
        let _pk: i64 = CreateMigrationRecord {
            version: migration.version,
            description: migration.description.clone(),
            checksum: migration.checksum.clone(),
            success: false, // dirty state
        }
        .insert::<MigrationRecord>()
        .returning_pk(tx)
        .await?;

        // Execute migration SQL
        tx.batch_execute(&migration.sql).await?;

        // Mark as success using UpdateBuilder
        let elapsed_ms = start.elapsed().as_millis() as i64;
        MigrationRecord::update()
            .set(MigrationRecord::COLUMNS.success, true)
            .set(MigrationRecord::COLUMNS.execution_time_ms, Some(elapsed_ms))
            .filter(MigrationRecord::COLUMNS.version.eq(migration.version))
            .execute(tx)
            .await?;

        Ok(())
    }

    /// Take the transaction-scoped migration lock; PostgreSQL releases it when `tx` ends.
    async fn lock_xact(tx: &Transaction<'_>) -> Result<(), MigrateError> {
        let values: Vec<Value> = vec![MIGRATION_LOCK_ID.into_value()];
        let params: Vec<&(dyn tokio_postgres::types::ToSql + Sync)> =
            values.iter().map(|v| v.as_param()).collect();

        tx.execute("SELECT pg_advisory_xact_lock($1)", &params)
            .await?;
        Ok(())
    }

    async fn lock(&self, conn: &mut Connection) -> Result<(), MigrateError> {
        let values: Vec<Value> = vec![MIGRATION_LOCK_ID.into_value()];
        let params: Vec<&(dyn tokio_postgres::types::ToSql + Sync)> =
            values.iter().map(|v| v.as_param()).collect();

        conn.execute("SELECT pg_advisory_lock($1)", &params).await?;
        Ok(())
    }

    async fn unlock(&self, conn: &mut Connection) -> Result<(), MigrateError> {
        let values: Vec<Value> = vec![MIGRATION_LOCK_ID.into_value()];
        let params: Vec<&(dyn tokio_postgres::types::ToSql + Sync)> =
            values.iter().map(|v| v.as_param()).collect();

        conn.execute("SELECT pg_advisory_unlock($1)", &params)
            .await?;
        Ok(())
    }
}

/// Build a [`Migrator`] from an [`embed_migrations!`](crate::embed_migrations) expansion.
///
/// Implementation detail of the macro, reachable only through `conservator::__private`; not part
/// of the public API.
pub fn migrator_from_embedded(embedded: &[EmbeddedMigration]) -> Migrator {
    Migrator::from_embedded(embedded)
}

impl Default for Migrator {
    fn default() -> Self {
        Self::new()
    }
}

/// Report of migration run
#[derive(Debug, Default)]
pub struct MigrateReport {
    /// Number of migrations skipped (already applied)
    pub skipped: usize,
    /// Applied migrations with details
    pub applied: Vec<AppliedInfo>,
}

impl MigrateReport {
    /// Check if any migrations were applied
    pub fn has_applied(&self) -> bool {
        !self.applied.is_empty()
    }

    /// Total number of migrations processed
    pub fn total(&self) -> usize {
        self.skipped + self.applied.len()
    }
}

/// Information about an applied migration
#[derive(Debug)]
pub struct AppliedInfo {
    pub version: i64,
    pub description: String,
    pub duration: std::time::Duration,
}

impl std::fmt::Display for MigrateReport {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if self.applied.is_empty() {
            write!(f, "No pending migrations")?;
        } else {
            writeln!(f, "Applied {} migration(s):", self.applied.len())?;
            for info in &self.applied {
                writeln!(
                    f,
                    "  {} - {} ({:.2?})",
                    info.version, info.description, info.duration
                )?;
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_migration_checksum() {
        let m1 = Migration::new(1, "test", "CREATE TABLE foo (id INT)");
        let m2 = Migration::new(1, "test", "CREATE TABLE foo (id INT)");
        let m3 = Migration::new(1, "test", "CREATE TABLE bar (id INT)");

        assert_eq!(m1.checksum, m2.checksum);
        assert_ne!(m1.checksum, m3.checksum);
    }

    #[test]
    fn test_from_path_rejects_duplicate_versions() {
        let dir = std::env::temp_dir().join(format!(
            "conservator_from_path_duplicate_{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("0001_a.sql"), "SELECT 1;").unwrap();
        fs::write(dir.join("01_b.sql"), "SELECT 1;").unwrap();

        let err = Migrator::from_path(&dir).unwrap_err();
        assert!(
            matches!(&err, MigrateError::InvalidFilename(msg) if msg.contains("duplicate migration version 1")),
            "{err}"
        );

        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn test_migrator_sorting() {
        let mut migrator = Migrator::new();
        migrator.add_migration(Migration::new(3, "third", "SELECT 3"));
        migrator.add_migration(Migration::new(1, "first", "SELECT 1"));
        migrator.add_migration(Migration::new(2, "second", "SELECT 2"));

        assert_eq!(migrator.migrations[0].version, 1);
        assert_eq!(migrator.migrations[1].version, 2);
        assert_eq!(migrator.migrations[2].version, 3);
    }
}
