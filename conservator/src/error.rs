use thiserror::Error;

/// 统一的错误类型
#[derive(Error, Debug)]
pub enum Error {
    /// tokio-postgres 错误
    #[error("PostgreSQL error: {0}")]
    Postgres(#[from] tokio_postgres::Error),

    /// deadpool-postgres 连接池错误
    #[error("Pool error: {0}")]
    Pool(#[from] deadpool_postgres::PoolError),

    /// deadpool-postgres 连接池创建错误
    #[error("Create pool error: {0}")]
    CreatePool(#[from] deadpool_postgres::CreatePoolError),

    /// deadpool-postgres 配置错误
    #[error("Config error: {0}")]
    Config(#[from] deadpool_postgres::ConfigError),

    /// URL 解析错误
    #[error("URL parse error: {0}")]
    UrlParse(String),

    /// TLS configuration or initialization error
    #[error("TLS error: {0}")]
    Tls(String),

    /// Query returned no rows when one was expected
    #[error("Query returned no rows, expected one")]
    RowNotFound,

    /// Query returned more than one row
    #[error("Query returned {0} rows, expected one")]
    TooManyRows(usize),

    /// Invalid SQL query or identifier configuration
    #[error("Invalid query: {0}")]
    InvalidQuery(String),

    /// Invalid connection pool settings (for example `max_size = 0`)
    #[error("Invalid pool configuration: {0}")]
    InvalidPoolConfig(String),
}

impl Error {
    /// Returns the PostgreSQL [`SqlState`](tokio_postgres::error::SqlState) if this error
    /// carries a PostgreSQL database error code (either directly via [`Error::Postgres`] or
    /// wrapped inside [`deadpool_postgres::PoolError::Backend`]).
    pub fn sql_state(&self) -> Option<&tokio_postgres::error::SqlState> {
        match self {
            Error::Postgres(err) => err.code(),
            Error::Pool(deadpool_postgres::PoolError::Backend(err)) => err.code(),
            _ => None,
        }
    }

    /// Returns the violated PostgreSQL constraint name (e.g. `"uq_users_email"`),
    /// if this error carries a PostgreSQL database error with a constraint field.
    pub fn constraint_name(&self) -> Option<&str> {
        match self {
            Error::Postgres(err) => err.as_db_error().and_then(|db| db.constraint()),
            Error::Pool(deadpool_postgres::PoolError::Backend(err)) => {
                err.as_db_error().and_then(|db| db.constraint())
            }
            _ => None,
        }
    }

    /// Returns `true` if this error is a PostgreSQL unique constraint violation
    /// (SQLSTATE `23505`).
    pub fn is_unique_violation(&self) -> bool {
        self.sql_state() == Some(&tokio_postgres::error::SqlState::UNIQUE_VIOLATION)
    }

    /// Returns `true` if this error is a PostgreSQL foreign key constraint violation
    /// (SQLSTATE `23503`).
    pub fn is_foreign_key_violation(&self) -> bool {
        self.sql_state() == Some(&tokio_postgres::error::SqlState::FOREIGN_KEY_VIOLATION)
    }

    /// Returns `true` if this error is a PostgreSQL `CHECK` constraint violation
    /// (SQLSTATE `23514`).
    pub fn is_check_violation(&self) -> bool {
        self.sql_state() == Some(&tokio_postgres::error::SqlState::CHECK_VIOLATION)
    }
}

#[cfg(test)]
mod tests {
    use super::Error;

    #[test]
    fn test_non_postgres_errors_return_none_and_false_for_sql_state_helpers() {
        let cases = [
            Error::UrlParse("bad url".to_string()),
            Error::Tls("bad tls".to_string()),
            Error::TooManyRows(2),
            Error::InvalidQuery("bad query".to_string()),
        ];

        for err in cases {
            assert_eq!(err.sql_state(), None);
            assert_eq!(err.constraint_name(), None);
            assert!(!err.is_unique_violation());
            assert!(!err.is_foreign_key_violation());
            assert!(!err.is_check_violation());
        }
    }
}
