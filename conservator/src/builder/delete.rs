use crate::{Domain, Error, Executor, Expression, Selectable, SqlResult, TransactionalExecutor};
use std::marker::PhantomData;

fn returning_columns<T: Domain>() -> String {
    T::COLUMN_NAMES
        .iter()
        .map(|name| format!("\"{}\"", name.replace('"', "\"\"")))
        .collect::<Vec<_>>()
        .join(", ")
}

pub struct DeleteBuilder<T: Domain, const FILTER_SET: bool = false> {
    filter_expr: Option<Expression>,
    _phantom: PhantomData<T>,
}

impl<T: Domain, const FILTER_SET: bool> Default for DeleteBuilder<T, FILTER_SET> {
    fn default() -> Self {
        Self {
            filter_expr: None,
            _phantom: PhantomData,
        }
    }
}

impl<T: Domain, const FILTER_SET: bool> DeleteBuilder<T, FILTER_SET> {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn filter(self, expr: Expression) -> DeleteBuilder<T, true> {
        let updated_expr = match self.filter_expr {
            Some(filter_expr) => filter_expr & expr,
            None => expr,
        };
        DeleteBuilder::<T, true> {
            filter_expr: Some(updated_expr),
            _phantom: self._phantom,
        }
    }
}

impl<T: Domain> DeleteBuilder<T, true> {
    fn try_build_inner(self, returning: Option<&str>) -> Result<SqlResult, Error> {
        let mut sql = String::new();
        sql.push_str("DELETE FROM ");
        sql.push_str(T::TABLE_NAME);

        let values = if let Some(filter_expr) = self.filter_expr {
            let result = filter_expr.try_build()?;
            sql.push_str(" WHERE ");
            sql.push_str(&result.sql);
            result.values
        } else {
            Vec::new()
        };

        if let Some(cols) = returning {
            sql.push_str(" RETURNING ");
            sql.push_str(cols);
        }

        Ok(SqlResult { sql, values })
    }

    /// Validate and build the `DELETE` SQL statement (checking any [`Expression::raw`]
    /// placeholders).
    pub fn try_build(self) -> Result<SqlResult, Error> {
        self.try_build_inner(None)
    }

    /// Build the `DELETE` SQL statement.
    ///
    /// # Panics
    ///
    /// Panics if the `WHERE` filter contains an invalid [`Expression::raw`] template. Use
    /// [`Self::try_build`] to receive [`Error::InvalidQuery`] instead of panicking.
    pub fn build(self) -> SqlResult {
        let mut sql = String::new();
        sql.push_str("DELETE FROM ");
        sql.push_str(T::TABLE_NAME);

        let values = if let Some(filter_expr) = self.filter_expr {
            let result = filter_expr.build();
            sql.push_str(" WHERE ");
            sql.push_str(&result.sql);
            result.values
        } else {
            Vec::new()
        };

        SqlResult { sql, values }
    }

    pub async fn execute<E: Executor>(self, executor: &E) -> Result<u64, Error> {
        let sql_result = self.try_build()?;
        let prepared = super::PreparedParams::new(sql_result.values)?;
        let param_refs = prepared.as_params();

        executor.execute(&sql_result.sql, &param_refs).await
    }

    /// Execute `DELETE ... RETURNING` inside a transaction, expecting at most one deleted row.
    ///
    /// Returns `Ok(None)` when no row matched the `WHERE` filter, `Ok(Some(entity))` when one
    /// row was deleted, or `Err(Error::TooManyRows(n))` if more than one row was deleted.
    ///
    /// Requires a [`TransactionalExecutor`] (such as [`crate::Transaction`] or a savepoint) so
    /// that an unexpected [`Error::TooManyRows`] can be rolled back atomically instead of
    /// silently committing multi-row deletes under autocommit. Outside a transaction, use
    /// [`Self::returning_all`] (or start a transaction via `conn.begin().await?`).
    pub async fn returning_optional<E: TransactionalExecutor>(
        self,
        executor: &E,
    ) -> Result<Option<T>, Error>
    where
        T: Selectable,
    {
        let cols = returning_columns::<T>();
        let sql_result = self.try_build_inner(Some(&cols))?;
        let prepared = super::PreparedParams::new(sql_result.values)?;
        let param_refs = prepared.as_params();

        match executor.query_opt(&sql_result.sql, &param_refs).await? {
            Some(row) => Ok(Some(T::from_row(&row)?)),
            None => Ok(None),
        }
    }

    /// Execute `DELETE ... RETURNING` and return all deleted entities.
    pub async fn returning_all<E: Executor>(self, executor: &E) -> Result<Vec<T>, Error>
    where
        T: Selectable,
    {
        let cols = returning_columns::<T>();
        let sql_result = self.try_build_inner(Some(&cols))?;
        let prepared = super::PreparedParams::new(sql_result.values)?;
        let param_refs = prepared.as_params();

        let rows = executor.query(&sql_result.sql, &param_refs).await?;
        let mut results = Vec::with_capacity(rows.len());
        for row in rows {
            results.push(T::from_row(&row)?);
        }
        Ok(results)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Field, IntoValue};

    struct TestUser;

    impl Selectable for TestUser {
        const COLUMN_NAMES: &'static [&'static str] = &["id", "name"];

        fn from_row(_row: &crate::Row) -> Result<Self, Error> {
            Ok(Self)
        }
    }

    #[async_trait::async_trait]
    impl Domain for TestUser {
        const PK_FIELD_NAME: &'static str = "id";
        const TABLE_NAME: &'static str = "users";
        type PrimaryKey = i32;

        async fn save<E: Executor>(&self, _executor: &E) -> Result<(), Error> {
            Ok(())
        }
    }

    #[test]
    fn test_delete_try_build_and_returning_sql() {
        let id: Field<i32> = Field::new("id", "users", true);
        let res = DeleteBuilder::<TestUser>::new()
            .filter(id.eq(42) & Expression::raw("\"active\" = {}", vec![false.into_value()]))
            .try_build_inner(Some(&returning_columns::<TestUser>()))
            .unwrap();
        assert_eq!(
            res.sql,
            "DELETE FROM users WHERE (\"id\" = $1 AND (\"active\" = $2)) RETURNING \"id\", \"name\""
        );
        assert_eq!(res.values.len(), 2);

        let invalid = DeleteBuilder::<TestUser>::new()
            .filter(Expression::raw("\"active\" = {}", vec![]))
            .try_build();
        assert!(matches!(invalid, Err(Error::InvalidQuery(_))));
    }

    #[test]
    #[should_panic(expected = "invalid raw SQL template")]
    fn test_delete_build_panics_on_invalid_raw_template() {
        let _ = DeleteBuilder::<TestUser>::new()
            .filter(Expression::raw("\"active\" = {}", vec![]))
            .build();
    }
}
