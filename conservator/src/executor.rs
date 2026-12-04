//! 执行器抽象层
//!
//! 提供统一的数据库执行接口，支持 `tokio_postgres::Client` 和 `deadpool_postgres::Client`

use crate::Error;
use async_trait::async_trait;
use tokio_postgres::{Row, types::FromSql, types::ToSql};

/// 统一的数据库执行器 trait
///
/// 此 trait 抽象了不同 PostgreSQL 客户端的执行接口，允许统一使用 `tokio_postgres::Client`
/// 和 `deadpool_postgres::Client`。
#[async_trait]
pub trait Executor: Send + Sync {
    /// 执行一个不返回行的 SQL 语句（如 INSERT、UPDATE、DELETE）
    ///
    /// # Arguments
    ///
    /// * `query` - SQL 查询字符串
    /// * `params` - 查询参数
    ///
    /// # Returns
    ///
    /// 返回受影响的行数
    async fn execute(&self, query: &str, params: &[&(dyn ToSql + Sync)]) -> Result<u64, Error>;

    /// 执行一个返回单行的 SQL 查询
    ///
    /// # Arguments
    ///
    /// * `query` - SQL 查询字符串
    /// * `params` - 查询参数
    ///
    /// # Returns
    ///
    /// 返回单行结果，如果查询返回多行或没有行，则返回错误
    async fn query_one(&self, query: &str, params: &[&(dyn ToSql + Sync)]) -> Result<Row, Error>;

    /// 执行一个返回多行的 SQL 查询
    ///
    /// # Arguments
    ///
    /// * `query` - SQL 查询字符串
    /// * `params` - 查询参数
    ///
    /// # Returns
    ///
    /// 返回所有行的结果
    async fn query(&self, query: &str, params: &[&(dyn ToSql + Sync)]) -> Result<Vec<Row>, Error>;

    /// 执行一个返回标量值的 SQL 查询
    ///
    /// # Arguments
    ///
    /// * `query` - SQL 查询字符串
    /// * `params` - 查询参数
    ///
    /// # Returns
    ///
    /// 返回第一行第一列的值；无结果行时返回 `Error::RowNotFound`，多于一行时返回 `Error::TooManyRows`
    async fn query_scalar<T>(
        &self,
        query: &str,
        params: &[&(dyn ToSql + Sync)],
    ) -> Result<T, Error>
    where
        T: for<'r> FromSql<'r>;

    /// 执行一个返回可选行的 SQL 查询
    ///
    /// # Arguments
    ///
    /// * `query` - SQL 查询字符串
    /// * `params` - 查询参数
    ///
    /// # Returns
    ///
    /// 返回 Some(Row) 如果查询返回一行，None 如果没有行，如果返回多行则返回错误
    async fn query_opt(
        &self,
        query: &str,
        params: &[&(dyn ToSql + Sync)],
    ) -> Result<Option<Row>, Error>;
}

/// Marker trait for [`Executor`] types running inside an explicit PostgreSQL transaction
/// (or savepoint).
///
/// Implemented only for [`crate::Transaction`], `deadpool_postgres::Transaction`,
/// `tokio_postgres::Transaction`, and shared references to them — never for non-transactional
/// pools or connections ([`crate::PooledConnection`], [`crate::Connection`],
/// `deadpool_postgres::Client`, `tokio_postgres::Client`).
///
/// Mutating queries that assert at most one affected row (such as
/// [`crate::UpdateBuilder::returning_optional`] and [`crate::DeleteBuilder::returning_optional`])
/// require `TransactionalExecutor` so that an unexpected [`Error::TooManyRows`] leaves the
/// caller inside a transaction that can be rolled back instead of silently committing
/// multi-row changes under autocommit. Outside a transaction, use `returning_all`.
///
/// # Implementing for your own types
///
/// The trait is not sealed: downstream crates may implement it for their own executor
/// wrappers, for example a repository type that holds a `&Transaction<'_>` and forwards to it.
/// Implement it only when every query sent through the type runs inside an open transaction or
/// savepoint. Implementing it for a type that can run in autocommit mode (a pool, a plain
/// connection, or a wrapper that may hold either) removes the guarantee described above.
pub trait TransactionalExecutor: Executor {}

impl<T: TransactionalExecutor + ?Sized> TransactionalExecutor for &T {}

/// Helper function to handle optional query result
///
/// Returns:
/// - `Ok(None)` if rows is empty
/// - `Ok(Some(row))` if exactly one row
/// - `Err` if multiple rows
pub(crate) async fn handle_query_opt<C>(
    _client: &C,
    _query: &str,
    _params: &[&(dyn ToSql + Sync)],
    rows: Vec<Row>,
) -> Result<Option<Row>, Error>
where
    C: tokio_postgres::GenericClient + Sync,
{
    match rows.len() {
        0 => Ok(None),
        1 => {
            // SAFETY: we just checked rows.len() == 1
            Ok(Some(rows.into_iter().next().expect(
                "BUG: vec has exactly one element but next() returned None",
            )))
        }
        count => Err(Error::TooManyRows(count)),
    }
}

/// 为 `tokio_postgres::Client` 实现 `Executor` trait
#[async_trait]
impl Executor for tokio_postgres::Client {
    async fn execute(&self, query: &str, params: &[&(dyn ToSql + Sync)]) -> Result<u64, Error> {
        use tokio_postgres::GenericClient;
        let stmt = self.prepare(query).await?;
        GenericClient::execute(self, &stmt, params)
            .await
            .map_err(Error::from)
    }

    async fn query_one(&self, query: &str, params: &[&(dyn ToSql + Sync)]) -> Result<Row, Error> {
        use tokio_postgres::GenericClient;
        let stmt = self.prepare(query).await?;
        GenericClient::query_one(self, &stmt, params)
            .await
            .map_err(Error::from)
    }

    async fn query(&self, query: &str, params: &[&(dyn ToSql + Sync)]) -> Result<Vec<Row>, Error> {
        use tokio_postgres::GenericClient;
        let stmt = self.prepare(query).await?;
        GenericClient::query(self, &stmt, params)
            .await
            .map_err(Error::from)
    }

    async fn query_scalar<T>(&self, query: &str, params: &[&(dyn ToSql + Sync)]) -> Result<T, Error>
    where
        T: for<'r> FromSql<'r>,
    {
        // Use fully-qualified `Executor::query_opt` so `tokio_postgres::Client` /
        // `Transaction` do not resolve to their inherent `query_opt` (which returns
        // `Error::Postgres` instead of `Error::TooManyRows` on multiple rows).
        let row = Executor::query_opt(self, query, params)
            .await?
            .ok_or(Error::RowNotFound)?;
        row.try_get(0).map_err(Error::from)
    }

    async fn query_opt(
        &self,
        query: &str,
        params: &[&(dyn ToSql + Sync)],
    ) -> Result<Option<Row>, Error> {
        use tokio_postgres::GenericClient;
        let stmt = self.prepare(query).await?;
        let rows = GenericClient::query(self, &stmt, params).await?;
        handle_query_opt(self, query, params, rows).await
    }
}

/// 为 `deadpool_postgres::Transaction` 实现 `Executor` trait
///
/// Always uses `prepare_cached` on the connection's `StatementCache` with no toggle,
/// LRU capacity bound, or automatic `0A000` stale-statement eviction. Prefer
/// [`crate::Transaction`] (via [`crate::PooledConnection`]) when you need caching
/// controls, bounded LRU eviction, or `0A000` handling.
#[async_trait]
impl<'a> Executor for deadpool_postgres::Transaction<'a> {
    async fn execute(&self, query: &str, params: &[&(dyn ToSql + Sync)]) -> Result<u64, Error> {
        let stmt = self.prepare_cached(query).await?;
        <tokio_postgres::Transaction as tokio_postgres::GenericClient>::execute(self, &stmt, params)
            .await
            .map_err(Error::from)
    }

    async fn query_one(&self, query: &str, params: &[&(dyn ToSql + Sync)]) -> Result<Row, Error> {
        let stmt = self.prepare_cached(query).await?;
        <tokio_postgres::Transaction as tokio_postgres::GenericClient>::query_one(
            self, &stmt, params,
        )
        .await
        .map_err(Error::from)
    }

    async fn query(&self, query: &str, params: &[&(dyn ToSql + Sync)]) -> Result<Vec<Row>, Error> {
        let stmt = self.prepare_cached(query).await?;
        <tokio_postgres::Transaction as tokio_postgres::GenericClient>::query(self, &stmt, params)
            .await
            .map_err(Error::from)
    }

    async fn query_scalar<T>(&self, query: &str, params: &[&(dyn ToSql + Sync)]) -> Result<T, Error>
    where
        T: for<'r> FromSql<'r>,
    {
        // Use fully-qualified `Executor::query_opt` so `tokio_postgres::Client` /
        // `Transaction` do not resolve to their inherent `query_opt` (which returns
        // `Error::Postgres` instead of `Error::TooManyRows` on multiple rows).
        let row = Executor::query_opt(self, query, params)
            .await?
            .ok_or(Error::RowNotFound)?;
        row.try_get(0).map_err(Error::from)
    }

    async fn query_opt(
        &self,
        query: &str,
        params: &[&(dyn ToSql + Sync)],
    ) -> Result<Option<Row>, Error> {
        let stmt = self.prepare_cached(query).await?;
        let rows = <tokio_postgres::Transaction as tokio_postgres::GenericClient>::query(
            self, &stmt, params,
        )
        .await?;
        handle_query_opt(self as &tokio_postgres::Transaction, query, params, rows).await
    }
}

impl<'a> TransactionalExecutor for deadpool_postgres::Transaction<'a> {}

/// 为 `tokio_postgres::Transaction` 实现 `Executor` trait
#[async_trait]
impl<'a> Executor for tokio_postgres::Transaction<'a> {
    async fn execute(&self, query: &str, params: &[&(dyn ToSql + Sync)]) -> Result<u64, Error> {
        use tokio_postgres::GenericClient;
        let stmt = self.prepare(query).await?;
        GenericClient::execute(self, &stmt, params)
            .await
            .map_err(Error::from)
    }

    async fn query_one(&self, query: &str, params: &[&(dyn ToSql + Sync)]) -> Result<Row, Error> {
        use tokio_postgres::GenericClient;
        let stmt = self.prepare(query).await?;
        GenericClient::query_one(self, &stmt, params)
            .await
            .map_err(Error::from)
    }

    async fn query(&self, query: &str, params: &[&(dyn ToSql + Sync)]) -> Result<Vec<Row>, Error> {
        use tokio_postgres::GenericClient;
        let stmt = self.prepare(query).await?;
        GenericClient::query(self, &stmt, params)
            .await
            .map_err(Error::from)
    }

    async fn query_scalar<T>(&self, query: &str, params: &[&(dyn ToSql + Sync)]) -> Result<T, Error>
    where
        T: for<'r> FromSql<'r>,
    {
        // Use fully-qualified `Executor::query_opt` so `tokio_postgres::Client` /
        // `Transaction` do not resolve to their inherent `query_opt` (which returns
        // `Error::Postgres` instead of `Error::TooManyRows` on multiple rows).
        let row = Executor::query_opt(self, query, params)
            .await?
            .ok_or(Error::RowNotFound)?;
        row.try_get(0).map_err(Error::from)
    }

    async fn query_opt(
        &self,
        query: &str,
        params: &[&(dyn ToSql + Sync)],
    ) -> Result<Option<Row>, Error> {
        use tokio_postgres::GenericClient;
        let stmt = self.prepare(query).await?;
        let rows = GenericClient::query(self, &stmt, params).await?;
        handle_query_opt(self as &tokio_postgres::Transaction, query, params, rows).await
    }
}

impl<'a> TransactionalExecutor for tokio_postgres::Transaction<'a> {}

/// 为 `deadpool_postgres::Client` 实现 `Executor` trait
///
/// Always uses `prepare_cached` on the connection's `StatementCache` with no toggle,
/// LRU capacity bound, or automatic `0A000` retry. Prefer [`crate::Connection`] or
/// [`crate::PooledConnection`] when you need caching controls, bounded LRU eviction,
/// or automatic recovery after DDL.
#[async_trait]
impl Executor for deadpool_postgres::Client {
    async fn execute(&self, query: &str, params: &[&(dyn ToSql + Sync)]) -> Result<u64, Error> {
        let stmt = self.prepare_cached(query).await?;
        <tokio_postgres::Client as tokio_postgres::GenericClient>::execute(self, &stmt, params)
            .await
            .map_err(Error::from)
    }

    async fn query_one(&self, query: &str, params: &[&(dyn ToSql + Sync)]) -> Result<Row, Error> {
        let stmt = self.prepare_cached(query).await?;
        <tokio_postgres::Client as tokio_postgres::GenericClient>::query_one(self, &stmt, params)
            .await
            .map_err(Error::from)
    }

    async fn query(&self, query: &str, params: &[&(dyn ToSql + Sync)]) -> Result<Vec<Row>, Error> {
        let stmt = self.prepare_cached(query).await?;
        <tokio_postgres::Client as tokio_postgres::GenericClient>::query(self, &stmt, params)
            .await
            .map_err(Error::from)
    }

    async fn query_scalar<T>(&self, query: &str, params: &[&(dyn ToSql + Sync)]) -> Result<T, Error>
    where
        T: for<'r> FromSql<'r>,
    {
        // Use fully-qualified `Executor::query_opt` so `tokio_postgres::Client` /
        // `Transaction` do not resolve to their inherent `query_opt` (which returns
        // `Error::Postgres` instead of `Error::TooManyRows` on multiple rows).
        let row = Executor::query_opt(self, query, params)
            .await?
            .ok_or(Error::RowNotFound)?;
        row.try_get(0).map_err(Error::from)
    }

    async fn query_opt(
        &self,
        query: &str,
        params: &[&(dyn ToSql + Sync)],
    ) -> Result<Option<Row>, Error> {
        let stmt = self.prepare_cached(query).await?;
        let rows =
            <tokio_postgres::Client as tokio_postgres::GenericClient>::query(self, &stmt, params)
                .await?;
        handle_query_opt(self as &tokio_postgres::Client, query, params, rows).await
    }
}
