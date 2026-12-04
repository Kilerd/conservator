use crate::expression::render_raw_sql_template;
use crate::{
    Domain, Error, Executor, Expression, Field, FieldInfo, Selectable, SqlResult,
    TransactionalExecutor, Value,
};
use std::marker::PhantomData;

enum UpdateAssignment {
    Value {
        field: FieldInfo,
        value: Value,
    },
    Raw {
        field: FieldInfo,
        expr_sql: &'static str,
        values: Vec<Value>,
    },
}

fn returning_columns<T: Domain>() -> String {
    T::COLUMN_NAMES
        .iter()
        .map(|name| format!("\"{}\"", name.replace('"', "\"\"")))
        .collect::<Vec<_>>()
        .join(", ")
}

/// UPDATE 查询构建器
///
/// 使用类型状态模式确保必须同时设置了 SET 和 FILTER 才能执行 update 操作。
/// 支持 `.set(...)`、可选字段 `.set_if_some(...)`、原生 SQL 表达式 `.set_raw(...)`，
/// 以及 `.execute(...)`、`.returning_optional(...)`、`.returning_all(...)`。
///
/// # Example
/// ```ignore
/// let result = User::update()
///     .set(User::COLUMNS.name, "new_name".to_string())
///     .set_if_some(User::COLUMNS.email, maybe_email)
///     .set_raw(User::COLUMNS.attempts, "\"attempts\" + 1", vec![])
///     .filter(User::COLUMNS.id.eq(1))
///     .build();
/// ```
pub struct UpdateBuilder<
    T: Domain,
    const SET_CALLED: bool = false,
    const FILTER_CALLED: bool = false,
> {
    /// 要更新的字段与赋值（绑定值或原生 SQL 表达式）
    updates: Vec<UpdateAssignment>,
    /// WHERE 条件
    filter_expr: Option<Expression>,
    _phantom: PhantomData<T>,
}

impl<T: Domain> Default for UpdateBuilder<T, false, false> {
    fn default() -> Self {
        Self {
            updates: Vec::new(),
            filter_expr: None,
            _phantom: PhantomData,
        }
    }
}

impl<T: Domain> UpdateBuilder<T, false, false> {
    pub fn new() -> Self {
        Self::default()
    }
}

impl<T: Domain, const SET_CALLED: bool, const FILTER_CALLED: bool>
    UpdateBuilder<T, SET_CALLED, FILTER_CALLED>
{
    /// Set a column to a bound value (`SET "col" = $n`).
    pub fn set<V: crate::IntoValue>(
        self,
        field: Field<V>,
        value: V,
    ) -> UpdateBuilder<T, true, FILTER_CALLED> {
        let mut updates = self.updates;
        updates.push(UpdateAssignment::Value {
            field: field.info(),
            value: value.into_value(),
        });
        UpdateBuilder::<T, true, FILTER_CALLED> {
            updates,
            filter_expr: self.filter_expr,
            _phantom: self._phantom,
        }
    }

    /// Conditionally set a column when `value` is `Some(v)`, preserving the current
    /// `SET_CALLED` typestate so optional PATCH fields can be chained or applied in `if`
    /// branches without changing builder types.
    ///
    /// Pair with at least one unconditional `.set(...)` or `.set_raw(...)` (for example
    /// `updated_at`) to satisfy the compile-time empty-`SET` guard.
    pub fn set_if_some<V: crate::IntoValue>(self, field: Field<V>, value: Option<V>) -> Self {
        let mut updates = self.updates;
        if let Some(v) = value {
            updates.push(UpdateAssignment::Value {
                field: field.info(),
                value: v.into_value(),
            });
        }
        Self {
            updates,
            filter_expr: self.filter_expr,
            _phantom: self._phantom,
        }
    }

    /// Set a column to a raw SQL expression with automatically renumbered bound parameters
    /// (for example `"attempts" + 1`, `now()`, or `"metadata" || {}::jsonb`).
    ///
    /// The rendered expression is wrapped in parentheses (`"col" = (<rendered>)`). Supports
    /// `{}` / `$?` sequential placeholders or 1-based `$1`, `$2`, ... positional placeholders
    /// (see [`Expression::raw`] for full placeholder and safety validation rules, including
    /// rejection of comments, semicolons, and unbalanced parentheses). Validation errors are
    /// reported as [`Error::InvalidQuery`] from [`UpdateBuilder::try_build`] and execution
    /// methods.
    ///
    /// # Security
    ///
    /// `expr_sql` is restricted to `&'static str` so untrusted runtime strings cannot be formatted
    /// into SQL. Pass dynamic values — including dynamic JSONB keys (e.g.
    /// `jsonb_set("spec", ARRAY[{}], {})`) — via `values`.
    pub fn set_raw<V>(
        self,
        field: Field<V>,
        expr_sql: &'static str,
        values: Vec<Value>,
    ) -> UpdateBuilder<T, true, FILTER_CALLED> {
        let mut updates = self.updates;
        updates.push(UpdateAssignment::Raw {
            field: field.info(),
            expr_sql,
            values,
        });
        UpdateBuilder::<T, true, FILTER_CALLED> {
            updates,
            filter_expr: self.filter_expr,
            _phantom: self._phantom,
        }
    }

    /// 添加额外的 WHERE 条件（AND 组合）
    pub fn filter(self, expr: Expression) -> UpdateBuilder<T, SET_CALLED, true> {
        let updated_expr = match self.filter_expr {
            Some(filter_expr) => filter_expr & expr,
            None => expr,
        };
        UpdateBuilder::<T, SET_CALLED, true> {
            updates: self.updates,
            filter_expr: Some(updated_expr),
            _phantom: self._phantom,
        }
    }
}

// 只有 SET_CALLED = true 且 FILTER_CALLED = true 时才能 build 和 execute
impl<T: Domain> UpdateBuilder<T, true, true> {
    fn try_build_inner(self, returning: Option<&str>) -> Result<SqlResult, Error> {
        let mut sql = String::new();
        sql.push_str("UPDATE ");
        sql.push_str(T::TABLE_NAME);
        sql.push_str(" SET ");

        let mut values = Vec::new();
        let mut param_idx = 1usize;

        for (i, assignment) in self.updates.into_iter().enumerate() {
            if i > 0 {
                sql.push_str(", ");
            }
            match assignment {
                UpdateAssignment::Value { field, value } => {
                    sql.push_str(&format!("\"{}\" = ${}", field.name, param_idx));
                    param_idx += 1;
                    values.push(value);
                }
                UpdateAssignment::Raw {
                    field,
                    expr_sql,
                    values: raw_values,
                } => {
                    let (rendered, next_idx) =
                        render_raw_sql_template(expr_sql, raw_values.len(), param_idx)?;
                    sql.push_str(&format!("\"{}\" = ({})", field.name, rendered));
                    param_idx = next_idx;
                    values.extend(raw_values);
                }
            }
        }

        if let Some(filter_expr) = self.filter_expr {
            let (filter_sql, filter_values, _) = filter_expr.try_build_with_offset(param_idx)?;
            sql.push_str(" WHERE ");
            sql.push_str(&filter_sql);
            values.extend(filter_values);
        }

        if let Some(cols) = returning {
            sql.push_str(" RETURNING ");
            sql.push_str(cols);
        }

        Ok(SqlResult { sql, values })
    }

    /// Validate and build the `UPDATE` SQL statement (checking any `set_raw` / `Expression::raw`
    /// placeholder counts).
    pub fn try_build(self) -> Result<SqlResult, Error> {
        self.try_build_inner(None)
    }

    /// 构建 SQL 语句
    ///
    /// # Panics
    ///
    /// Panics if any [`Self::set_raw`] or [`Expression::raw`] template is invalid (for example
    /// placeholder mismatch, comments, or unbalanced parentheses). Use [`Self::try_build`] to
    /// receive [`Error::InvalidQuery`] instead of panicking.
    pub fn build(self) -> SqlResult {
        let mut sql = String::new();
        sql.push_str("UPDATE ");
        sql.push_str(T::TABLE_NAME);
        sql.push_str(" SET ");

        let mut values = Vec::new();
        let mut param_idx = 1usize;

        // 构建 SET 子句
        for (i, assignment) in self.updates.into_iter().enumerate() {
            if i > 0 {
                sql.push_str(", ");
            }
            match assignment {
                UpdateAssignment::Value { field, value } => {
                    sql.push_str(&format!("\"{}\" = ${}", field.name, param_idx));
                    param_idx += 1;
                    values.push(value);
                }
                UpdateAssignment::Raw {
                    field,
                    expr_sql,
                    values: raw_values,
                } => {
                    let (rendered, next_idx) =
                        render_raw_sql_template(expr_sql, raw_values.len(), param_idx)
                            .unwrap_or_else(|err| {
                                panic!(
                                    "invalid raw SQL template in UpdateBuilder::build(): {err}; \
                                     use try_build() to handle errors without panicking"
                                )
                            });
                    sql.push_str(&format!("\"{}\" = ({})", field.name, rendered));
                    param_idx = next_idx;
                    values.extend(raw_values);
                }
            }
        }

        // 构建 WHERE 子句
        if let Some(filter_expr) = self.filter_expr {
            let (filter_sql, filter_values, _) = filter_expr.build_with_offset(param_idx);
            sql.push_str(" WHERE ");
            sql.push_str(&filter_sql);
            values.extend(filter_values);
        }

        SqlResult { sql, values }
    }

    /// 执行 UPDATE 语句
    pub async fn execute<E: Executor>(self, executor: &E) -> Result<u64, Error> {
        let sql_result = self.try_build()?;
        let prepared = super::PreparedParams::new(sql_result.values)?;
        let param_refs = prepared.as_params();

        executor.execute(&sql_result.sql, &param_refs).await
    }

    /// Execute `UPDATE ... RETURNING` inside a transaction, expecting at most one updated row.
    ///
    /// Returns `Ok(None)` when no row matched the `WHERE` filter, `Ok(Some(entity))` when one
    /// row was updated, or `Err(Error::TooManyRows(n))` if more than one row was updated.
    ///
    /// Requires a [`TransactionalExecutor`] (such as [`crate::Transaction`] or a savepoint) so
    /// that an unexpected [`Error::TooManyRows`] can be rolled back atomically instead of
    /// silently committing multi-row changes under autocommit. Outside a transaction, use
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

    /// Execute `UPDATE ... RETURNING` and return all updated entities.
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
    use crate::IntoValue;

    struct TestUser {
        #[allow(dead_code)]
        id: i32,
        #[allow(dead_code)]
        name: String,
        #[allow(dead_code)]
        email: String,
    }

    impl Selectable for TestUser {
        const COLUMN_NAMES: &'static [&'static str] = &["id", "name", "email"];

        fn from_row(row: &crate::Row) -> Result<Self, Error> {
            Ok(Self {
                id: row.try_get("id")?,
                name: row.try_get("name")?,
                email: row.try_get("email")?,
            })
        }
    }

    #[async_trait::async_trait]
    impl Domain for TestUser {
        const PK_FIELD_NAME: &'static str = "id";
        const TABLE_NAME: &'static str = "users";
        type PrimaryKey = i32;

        async fn save<E: Executor>(&self, _executor: &E) -> Result<(), Error> {
            unimplemented!()
        }
    }

    fn id_field() -> Field<i32> {
        Field::new("id", "users", true)
    }

    fn name_field() -> Field<String> {
        Field::new("name", "users", false)
    }

    fn email_field() -> Field<String> {
        Field::new("email", "users", false)
    }

    fn attempts_field() -> Field<i32> {
        Field::new("attempts", "users", false)
    }

    #[test]
    fn test_update_single_field() {
        let result = UpdateBuilder::<TestUser>::new()
            .set(name_field(), "new_name".to_string())
            .filter(id_field().eq(1))
            .build();

        assert_eq!(
            result.sql,
            "UPDATE users SET \"name\" = $1 WHERE \"id\" = $2"
        );
        assert_eq!(result.values.len(), 2);
    }

    #[test]
    fn test_update_multiple_fields() {
        let result = UpdateBuilder::<TestUser>::new()
            .set(name_field(), "new_name".to_string())
            .set(email_field(), "new@email.com".to_string())
            .filter(id_field().eq(1))
            .build();

        assert_eq!(
            result.sql,
            "UPDATE users SET \"name\" = $1, \"email\" = $2 WHERE \"id\" = $3"
        );
        assert_eq!(result.values.len(), 3);
    }

    #[test]
    fn test_update_with_complex_filter() {
        let result = UpdateBuilder::<TestUser>::new()
            .set(name_field(), "new_name".to_string())
            .filter(id_field().eq(1) & name_field().eq("old_name".to_string()))
            .build();

        assert!(result.sql.contains("UPDATE users SET"));
        assert!(result.sql.contains("WHERE"));
        assert_eq!(result.values.len(), 3);
    }

    #[test]
    fn test_filter_before_set() {
        // 先 filter 再 set 也应该可以
        let result = UpdateBuilder::<TestUser>::new()
            .filter(id_field().eq(1))
            .set(name_field(), "new_name".to_string())
            .build();

        assert_eq!(
            result.sql,
            "UPDATE users SET \"name\" = $1 WHERE \"id\" = $2"
        );
        assert_eq!(result.values.len(), 2);
    }

    #[test]
    fn test_update_set_if_some_set_raw_and_returning_sql() {
        let maybe_email: Option<String> = None;
        let maybe_name: Option<String> = Some("Patched".to_string());

        let result = UpdateBuilder::<TestUser>::new()
            .set_if_some(email_field(), maybe_email)
            .set_if_some(name_field(), maybe_name)
            .set_raw(
                attempts_field(),
                "\"attempts\" + {}",
                vec![1i32.into_value()],
            )
            .filter(id_field().eq(7))
            .try_build_inner(Some(&returning_columns::<TestUser>()))
            .unwrap();

        assert_eq!(
            result.sql,
            "UPDATE users SET \"name\" = $1, \"attempts\" = (\"attempts\" + $2) WHERE \"id\" = $3 RETURNING \"id\", \"name\", \"email\""
        );
        assert_eq!(result.values.len(), 3);

        // Zero-parameter raw SQL expression like now() or "attempts" + 1
        let no_param = UpdateBuilder::<TestUser>::new()
            .set_raw(attempts_field(), "\"attempts\" + 1", vec![])
            .filter(id_field().eq(7))
            .try_build()
            .unwrap();
        assert_eq!(
            no_param.sql,
            "UPDATE users SET \"attempts\" = (\"attempts\" + 1) WHERE \"id\" = $1"
        );
        assert_eq!(no_param.values.len(), 1);

        // Invalid raw placeholder count fails fast with InvalidQuery
        let invalid = UpdateBuilder::<TestUser>::new()
            .set_raw(attempts_field(), "\"attempts\" + {}", vec![])
            .filter(id_field().eq(7))
            .try_build();
        assert!(matches!(invalid, Err(Error::InvalidQuery(_))));

        // Line comment in set_raw with parameterless filter must be rejected so WHERE cannot
        // be commented out into a full-table UPDATE
        let deleted_at: Field<Option<String>> = Field::new("deleted_at", "users", false);
        let comment_attack = UpdateBuilder::<TestUser>::new()
            .set_raw(attempts_field(), "now() -- x", vec![])
            .filter(deleted_at.is_null())
            .try_build();
        assert!(matches!(comment_attack, Err(Error::InvalidQuery(_))));
    }

    #[test]
    #[should_panic(expected = "invalid raw SQL template")]
    fn test_update_build_panics_on_invalid_raw_template() {
        let _ = UpdateBuilder::<TestUser>::new()
            .set_raw(attempts_field(), "$1 + $2", vec![1i32.into_value()])
            .filter(id_field().eq(7))
            .build();
    }
}
