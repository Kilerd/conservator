use crate::expression::render_raw_sql_template;
use crate::{Creatable, Domain, Error, Executor, Field, Selectable, SqlResult, Value};
use std::marker::PhantomData;

/// Conflict target specification for PostgreSQL `INSERT ... ON CONFLICT`.
///
/// Column and constraint names are emitted as double-quoted PostgreSQL identifiers
/// (`"` escaped as `""`). Pass exact unquoted names (lowercase for standard unquoted
/// PostgreSQL identifiers, or exact case for quoted identifiers) without surrounding quotes.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum ConflictTarget {
    /// Omit an explicit conflict target (`ON CONFLICT`).
    ///
    /// PostgreSQL only permits an omitted target with `DO NOTHING`. Using
    /// `ConflictTarget::Any` with `on_conflict_do_update` returns [`Error::InvalidQuery`].
    Any,
    /// Match a unique index or constraint by column name(s):
    /// `ON CONFLICT ("col1", "col2")`.
    Columns(Vec<String>),
    /// Match a partial unique index by column name(s) and a static index predicate:
    /// `ON CONFLICT ("col1", ...) WHERE <predicate>`.
    ///
    /// # Security
    ///
    /// The `WHERE` predicate is interpolated verbatim as raw SQL so it can match
    /// PostgreSQL's partial unique index definition (for example,
    /// `"idempotency_key IS NOT NULL"` or `"deleted_at IS NULL"`). Accepting only
    /// `&'static str` prevents dynamically formatted untrusted input from being passed here.
    ColumnsWhere(Vec<String>, &'static str),
    /// Match a named unique or exclusion constraint:
    /// `ON CONFLICT ON CONSTRAINT "constraint_name"`.
    ///
    /// Note that PostgreSQL only allows exclusion constraints with `DO NOTHING`
    /// (`DO UPDATE` requires a unique constraint or unique index).
    Constraint(String),
}

impl ConflictTarget {
    /// Create an unspecified conflict target (`ON CONFLICT`, valid for `DO NOTHING` only).
    pub fn any() -> Self {
        Self::Any
    }

    /// Create a column-list conflict target (`ON CONFLICT ("col1", "col2")`).
    pub fn columns<I, S>(columns: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: AsRef<str>,
    {
        Self::Columns(
            columns
                .into_iter()
                .map(|s| s.as_ref().to_string())
                .collect(),
        )
    }

    /// Create a partial-index conflict target (`ON CONFLICT ("col1", ...) WHERE <predicate>`).
    ///
    /// # Security
    ///
    /// The `predicate` is emitted verbatim as raw SQL matching the partial unique index
    /// definition and is restricted to `&'static str` so untrusted runtime strings cannot
    /// be interpolated.
    pub fn columns_where<I, S>(columns: I, predicate: &'static str) -> Self
    where
        I: IntoIterator<Item = S>,
        S: AsRef<str>,
    {
        Self::ColumnsWhere(
            columns
                .into_iter()
                .map(|s| s.as_ref().to_string())
                .collect(),
            predicate,
        )
    }

    /// Create a named-constraint conflict target (`ON CONFLICT ON CONSTRAINT "name"`).
    pub fn constraint(name: impl Into<String>) -> Self {
        Self::Constraint(name.into())
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum ConflictAction {
    DoNothing,
    DoUpdate(Vec<String>),
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct OnConflict {
    target: ConflictTarget,
    action: ConflictAction,
}

impl OnConflict {
    fn to_sql(&self, insert_columns: Option<&[String]>) -> Result<String, Error> {
        let target_sql = match &self.target {
            ConflictTarget::Any => {
                if matches!(self.action, ConflictAction::DoUpdate(_)) {
                    return Err(Error::InvalidQuery(
                        "ON CONFLICT DO UPDATE requires an explicit conflict target \
                         (columns or constraint)"
                            .to_string(),
                    ));
                }
                String::new()
            }
            ConflictTarget::Columns(cols) => {
                let quoted = quote_column_list(cols)?;
                format!(" ({})", quoted)
            }
            ConflictTarget::ColumnsWhere(cols, predicate) => {
                let quoted = quote_column_list(cols)?;
                let trimmed = predicate.trim();
                if trimmed.is_empty() {
                    return Err(Error::InvalidQuery(
                        "ON CONFLICT WHERE predicate must not be empty".to_string(),
                    ));
                }
                if trimmed.contains('\0') {
                    return Err(Error::InvalidQuery(
                        "ON CONFLICT WHERE predicate must not contain NUL bytes".to_string(),
                    ));
                }
                format!(" ({}) WHERE {}", quoted, trimmed)
            }
            ConflictTarget::Constraint(name) => {
                let quoted = crate::conn::quote_pg_ident(name)?;
                format!(" ON CONSTRAINT {}", quoted)
            }
        };

        let action_sql = match &self.action {
            ConflictAction::DoNothing => "DO NOTHING".to_string(),
            ConflictAction::DoUpdate(update_cols) => {
                if update_cols.is_empty() {
                    return Err(Error::InvalidQuery(
                        "ON CONFLICT DO UPDATE requires at least one column to update".to_string(),
                    ));
                }
                let mut assignments = Vec::with_capacity(update_cols.len());
                for col in update_cols {
                    let quoted = crate::conn::quote_pg_ident(col)?;
                    match insert_columns {
                        Some(inserted) if !inserted.iter().any(|c| c == col) => {
                            return Err(Error::InvalidQuery(format!(
                                "ON CONFLICT DO UPDATE column '{}' is not in the INSERT column list \
                                 ({:?}); EXCLUDED would evaluate to the column default or NULL and \
                                 overwrite existing data",
                                col, inserted
                            )));
                        }
                        _ => {}
                    }
                    assignments.push(format!("{quoted} = EXCLUDED.{quoted}"));
                }
                format!("DO UPDATE SET {}", assignments.join(", "))
            }
        };

        Ok(format!("ON CONFLICT{} {}", target_sql, action_sql))
    }
}

/// Parse a `Creatable::get_columns()` column list such as `("email","name")` into unquoted
/// PostgreSQL column names so `ON CONFLICT DO UPDATE` can validate that updated columns are
/// present in the `INSERT` list.
fn parse_insert_column_list(columns_sql: &str) -> Result<Vec<String>, Error> {
    let trimmed = columns_sql.trim();
    let inner = trimmed
        .strip_prefix('(')
        .and_then(|s| s.strip_suffix(')'))
        .ok_or_else(|| {
            Error::InvalidQuery(format!(
                "malformed INSERT column list '{}': expected parenthesized column list",
                columns_sql
            ))
        })?;

    let mut cols = Vec::new();
    let bytes = inner.as_bytes();
    let mut i = 0;

    while i < bytes.len() {
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        if i >= bytes.len() {
            break;
        }

        if bytes[i] == b'"' {
            i += 1;
            let mut ident = String::new();
            let mut closed = false;
            while i < bytes.len() {
                if bytes[i] == b'"' {
                    if i + 1 < bytes.len() && bytes[i + 1] == b'"' {
                        ident.push('"');
                        i += 2;
                    } else {
                        i += 1;
                        closed = true;
                        break;
                    }
                } else {
                    let ch = inner[i..].chars().next().unwrap();
                    ident.push(ch);
                    i += ch.len_utf8();
                }
            }
            if !closed {
                return Err(Error::InvalidQuery(format!(
                    "unterminated quoted column name in INSERT column list '{}'",
                    columns_sql
                )));
            }
            cols.push(ident);
            while i < bytes.len() && bytes[i].is_ascii_whitespace() {
                i += 1;
            }
            if i < bytes.len() {
                if bytes[i] != b',' {
                    return Err(Error::InvalidQuery(format!(
                        "expected ',' in INSERT column list '{}'",
                        columns_sql
                    )));
                }
                i += 1;
            }
        } else {
            let start = i;
            while i < bytes.len() && bytes[i] != b',' {
                i += 1;
            }
            let ident = inner[start..i].trim();
            if ident.is_empty() {
                return Err(Error::InvalidQuery(format!(
                    "empty column name in INSERT column list '{}'",
                    columns_sql
                )));
            }
            cols.push(ident.to_string());
            if i < bytes.len() && bytes[i] == b',' {
                i += 1;
            }
        }
    }

    Ok(cols)
}

fn quote_column_list(cols: &[String]) -> Result<String, Error> {
    if cols.is_empty() {
        return Err(Error::InvalidQuery(
            "ON CONFLICT columns target must not be empty".to_string(),
        ));
    }
    let mut quoted = Vec::with_capacity(cols.len());
    for col in cols {
        quoted.push(crate::conn::quote_pg_ident(col)?);
    }
    Ok(quoted.join(", "))
}

enum InsertSlot {
    Value(Value),
    Raw {
        expr_sql: &'static str,
        values: Vec<Value>,
    },
}

/// 构建返回列名的 SQL 片段
fn returning_columns<T: Domain>() -> String {
    T::COLUMN_NAMES
        .iter()
        .map(|name| format!("\"{}\"", name.replace('"', "\"\"")))
        .collect::<Vec<_>>()
        .join(", ")
}

/// INSERT 查询构建器
///
/// 用于构建 INSERT 语句，支持 `ON CONFLICT DO NOTHING` / `DO UPDATE`、通过 [`Self::set_raw`]
/// 为指定列写入参数化 SQL 表达式（如 `now()` 或 `CASE ...`）以及多种返回方式。
///
/// # Example
/// ```ignore
/// use conservator::ConflictTarget;
///
/// // 返回主键
/// let pk = CreateUser { name: "test".into(), email: "a@b.com".into() }
///     .insert::<User>()
///     .returning_pk(db)
///     .await?;
///
/// // 幂等插入（冲突时不中断事务，无插入时返回 None）
/// let inserted = CreateUser { name: "test".into(), email: "a@b.com".into() }
///     .insert::<User>()
///     .on_conflict_do_nothing(ConflictTarget::columns(["email"]))
///     .returning_entity_optional(db)
///     .await?;
///
/// // Upsert（冲突时更新指定列，并配合 set_raw 刷新时间戳）
/// let upserted = CreateUser { name: "updated".into(), email: "a@b.com".into() }
///     .insert::<User>()
///     .set_raw(User::COLUMNS.updated_at, "now()", vec![])
///     .on_conflict_do_update(ConflictTarget::columns(["email"]), ["name", "updated_at"])
///     .returning_entity(db)
///     .await?;
/// ```
pub struct InsertBuilder<T: Domain, C: Creatable> {
    data: C,
    on_conflict: Option<OnConflict>,
    raw_columns: Vec<(String, &'static str, Vec<Value>)>,
    _phantom: PhantomData<T>,
}

impl<T: Domain, C: Creatable> InsertBuilder<T, C> {
    pub fn new(data: C) -> Self {
        Self {
            data,
            on_conflict: None,
            raw_columns: Vec::new(),
            _phantom: PhantomData,
        }
    }

    /// Add an `ON CONFLICT ... DO NOTHING` clause to suppress unique/exclusion constraint errors.
    ///
    /// Inside a PostgreSQL transaction, prefer `on_conflict_do_nothing` with
    /// [`Self::execute`], [`Self::returning_pk_optional`], or
    /// [`Self::returning_entity_optional`] over catching SQLSTATE `23505`, because a
    /// constraint violation aborts the surrounding transaction (`25P02`).
    ///
    /// Calling `on_conflict_*` multiple times replaces the previous conflict clause.
    pub fn on_conflict_do_nothing(mut self, target: ConflictTarget) -> Self {
        self.on_conflict = Some(OnConflict {
            target,
            action: ConflictAction::DoNothing,
        });
        self
    }

    /// Add an `ON CONFLICT ... DO UPDATE SET "col" = EXCLUDED."col", ...` upsert clause.
    ///
    /// `target` must be an explicit column list, partial-index target, or unique constraint name
    /// (`ConflictTarget::Any` is rejected with [`Error::InvalidQuery`]; PostgreSQL only supports
    /// exclusion constraints with `DO NOTHING`). `update_columns` must contain at least one column
    /// name; each column name is double-quoted as a PostgreSQL identifier.
    ///
    /// # `EXCLUDED` Column Validation
    ///
    /// In PostgreSQL, `EXCLUDED` represents the proposed insert row: any column omitted from the
    /// `INSERT` column list evaluates to its column default or `NULL` in `EXCLUDED` and would
    /// silently overwrite existing data. Every column in `update_columns` is therefore validated
    /// at build time to be a subset of the effective `INSERT` column list (the [`Creatable`]
    /// columns plus any columns added via [`Self::set_raw`]); listing an un-inserted column
    /// returns [`Error::InvalidQuery`].
    ///
    /// Calling `on_conflict_*` multiple times replaces the previous conflict clause.
    pub fn on_conflict_do_update<I, S>(mut self, target: ConflictTarget, update_columns: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: AsRef<str>,
    {
        let cols = update_columns
            .into_iter()
            .map(|s| s.as_ref().to_string())
            .collect();
        self.on_conflict = Some(OnConflict {
            target,
            action: ConflictAction::DoUpdate(cols),
        });
        self
    }

    /// Assign a column to a raw SQL expression with automatically renumbered bound parameters
    /// (for example `now()`, `now() + interval '1 hour'`, or `CASE WHEN {} THEN {} ELSE {} END`).
    ///
    /// - If `field` is **not** present in the [`Creatable`] struct, the column and expression
    ///   are appended to the `INSERT` column and `VALUES` lists (and included in the effective
    ///   `INSERT` column list validated by [`Self::on_conflict_do_update`]).
    /// - If `field` **is** already present in the [`Creatable`] struct (or was set by an earlier
    ///   `set_raw` call), its slot is replaced in place so the column is never listed twice and
    ///   parameter indices stay contiguous.
    ///
    /// Each rendered expression is wrapped in parentheses inside `VALUES (...)`. Supports
    /// `{}` / `$?` sequential placeholders or 1-based `$1`, `$2`, ... positional placeholders
    /// (see [`crate::Expression::raw`] for validation rules, including rejection of comments,
    /// semicolons, and unbalanced parentheses).
    ///
    /// # Security
    ///
    /// `expr_sql` is restricted to `&'static str` so untrusted runtime strings cannot be formatted
    /// into SQL. Pass dynamic values — including dynamic JSONB keys (e.g.
    /// `jsonb_build_object({}, {})`) — via `values`.
    pub fn set_raw<V>(
        mut self,
        field: Field<V>,
        expr_sql: &'static str,
        values: Vec<Value>,
    ) -> Self {
        self.raw_columns
            .push((field.name.to_string(), expr_sql, values));
        self
    }

    fn try_build_sql(self, returning: Option<&str>) -> Result<SqlResult, Error> {
        let returning_sql = match returning {
            Some(cols) => format!(" RETURNING {}", cols),
            None => String::new(),
        };

        if self.raw_columns.is_empty() {
            let columns_sql = self.data.get_columns();
            let conflict_sql = match &self.on_conflict {
                Some(conflict) => {
                    let inserted_cols = parse_insert_column_list(columns_sql)?;
                    format!(" {}", conflict.to_sql(Some(&inserted_cols))?)
                }
                None => String::new(),
            };
            let sql = format!(
                "INSERT INTO {} {} VALUES {}{}{}",
                T::TABLE_NAME,
                columns_sql,
                self.data.get_insert_sql(),
                conflict_sql,
                returning_sql
            );
            return Ok(SqlResult {
                sql,
                values: self.data.get_values(),
            });
        }

        let base_cols = parse_insert_column_list(self.data.get_columns())?;
        let base_vals = self.data.get_values();
        if base_cols.len() != base_vals.len() {
            return Err(Error::InvalidQuery(format!(
                "Creatable column count ({}) does not match value count ({})",
                base_cols.len(),
                base_vals.len()
            )));
        }

        let mut slots: Vec<(String, InsertSlot)> = base_cols
            .into_iter()
            .zip(base_vals)
            .map(|(col, val)| (col, InsertSlot::Value(val)))
            .collect();

        for (col_name, expr_sql, raw_vals) in self.raw_columns {
            crate::conn::quote_pg_ident(&col_name)?;
            let new_slot = InsertSlot::Raw {
                expr_sql,
                values: raw_vals,
            };
            if let Some((_, existing)) = slots.iter_mut().find(|(c, _)| c == &col_name) {
                *existing = new_slot;
            } else {
                slots.push((col_name, new_slot));
            }
        }

        let effective_cols: Vec<String> = slots.iter().map(|(c, _)| c.clone()).collect();
        let conflict_sql = match &self.on_conflict {
            Some(conflict) => format!(" {}", conflict.to_sql(Some(&effective_cols))?),
            None => String::new(),
        };

        let mut quoted_cols = Vec::with_capacity(slots.len());
        let mut value_exprs = Vec::with_capacity(slots.len());
        let mut all_values = Vec::new();
        let mut param_idx = 1usize;

        for (col_name, slot) in slots {
            quoted_cols.push(crate::conn::quote_pg_ident(&col_name)?);
            match slot {
                InsertSlot::Value(val) => {
                    value_exprs.push(format!("${}", param_idx));
                    param_idx += 1;
                    all_values.push(val);
                }
                InsertSlot::Raw { expr_sql, values } => {
                    let (rendered, next_idx) =
                        render_raw_sql_template(expr_sql, values.len(), param_idx)?;
                    value_exprs.push(format!("({})", rendered));
                    param_idx = next_idx;
                    all_values.extend(values);
                }
            }
        }

        let sql = format!(
            "INSERT INTO {} ({}) VALUES ({}){}{}",
            T::TABLE_NAME,
            quoted_cols.join(", "),
            value_exprs.join(", "),
            conflict_sql,
            returning_sql
        );

        Ok(SqlResult {
            sql,
            values: all_values,
        })
    }

    /// 执行 INSERT（不返回行），返回受影响的行数
    ///
    /// 生成: `INSERT INTO table (cols) VALUES (vals)[ ON CONFLICT ...]`
    ///
    /// 配合 [`Self::on_conflict_do_nothing`] 时，发生冲突且跳过插入会返回 `Ok(0)`。
    pub async fn execute<E: Executor>(self, executor: &E) -> Result<u64, Error> {
        let sql_result = self.try_build_sql(None)?;
        let prepared = super::PreparedParams::new(sql_result.values)?;
        let param_refs = prepared.as_params();

        executor.execute(&sql_result.sql, &param_refs).await
    }

    /// 执行 INSERT 并返回主键
    ///
    /// 生成: `INSERT INTO table (cols) VALUES (vals)[ ON CONFLICT ...] RETURNING "pk_field"`
    ///
    /// 若配置了 [`Self::on_conflict_do_nothing`]，发生冲突时不会返回任何行，建议改用
    /// [`Self::returning_pk_optional`]。
    pub async fn returning_pk<E: Executor>(self, executor: &E) -> Result<T::PrimaryKey, Error>
    where
        T::PrimaryKey: for<'r> tokio_postgres::types::FromSql<'r>,
    {
        let pk_col = crate::conn::quote_pg_ident(T::PK_FIELD_NAME)?;
        let sql_result = self.try_build_sql(Some(&pk_col))?;
        let prepared = super::PreparedParams::new(sql_result.values)?;
        let param_refs = prepared.as_params();

        executor
            .query_scalar::<T::PrimaryKey>(&sql_result.sql, &param_refs)
            .await
    }

    /// 执行 INSERT 并返回可选主键
    ///
    /// 生成: `INSERT INTO table (cols) VALUES (vals)[ ON CONFLICT ...] RETURNING "pk_field"`
    ///
    /// 当 [`Self::on_conflict_do_nothing`] 触发冲突而未插入行时返回 `Ok(None)`，否则返回 `Ok(Some(pk))`。
    pub async fn returning_pk_optional<E: Executor>(
        self,
        executor: &E,
    ) -> Result<Option<T::PrimaryKey>, Error>
    where
        T::PrimaryKey: for<'r> tokio_postgres::types::FromSql<'r>,
    {
        let pk_col = crate::conn::quote_pg_ident(T::PK_FIELD_NAME)?;
        let sql_result = self.try_build_sql(Some(&pk_col))?;
        let prepared = super::PreparedParams::new(sql_result.values)?;
        let param_refs = prepared.as_params();

        match executor.query_opt(&sql_result.sql, &param_refs).await? {
            Some(row) => Ok(Some(row.try_get::<_, T::PrimaryKey>(0)?)),
            None => Ok(None),
        }
    }

    /// 执行 INSERT 并返回完整实体
    ///
    /// 生成: `INSERT INTO table (cols) VALUES (vals)[ ON CONFLICT ...] RETURNING "col1", "col2", ...`
    ///
    /// 若配置了 [`Self::on_conflict_do_nothing`]，发生冲突时不会返回任何行，建议改用
    /// [`Self::returning_entity_optional`]。
    pub async fn returning_entity<E: Executor>(self, executor: &E) -> Result<T, Error>
    where
        T: Selectable,
    {
        let returning = returning_columns::<T>();
        let sql_result = self.try_build_sql(Some(&returning))?;
        let prepared = super::PreparedParams::new(sql_result.values)?;
        let param_refs = prepared.as_params();

        let row = executor.query_one(&sql_result.sql, &param_refs).await?;
        T::from_row(&row)
    }

    /// 执行 INSERT 并返回可选完整实体
    ///
    /// 生成: `INSERT INTO table (cols) VALUES (vals)[ ON CONFLICT ...] RETURNING "col1", "col2", ...`
    ///
    /// 当 [`Self::on_conflict_do_nothing`] 触发冲突而未插入行时返回 `Ok(None)`，否则返回 `Ok(Some(entity))`。
    pub async fn returning_entity_optional<E: Executor>(
        self,
        executor: &E,
    ) -> Result<Option<T>, Error>
    where
        T: Selectable,
    {
        let returning = returning_columns::<T>();
        let sql_result = self.try_build_sql(Some(&returning))?;
        let prepared = super::PreparedParams::new(sql_result.values)?;
        let param_refs = prepared.as_params();

        match executor.query_opt(&sql_result.sql, &param_refs).await? {
            Some(row) => Ok(Some(T::from_row(&row)?)),
            None => Ok(None),
        }
    }
}

pub struct InsertManyBuilder<T: Domain, C: Creatable> {
    data: Vec<C>,
    on_conflict: Option<OnConflict>,
    _phantom: PhantomData<T>,
}

impl<T: Domain, C: Creatable> InsertManyBuilder<T, C> {
    pub fn new(data: Vec<C>) -> Self {
        Self {
            data,
            on_conflict: None,
            _phantom: PhantomData,
        }
    }

    /// Add an `ON CONFLICT ... DO NOTHING` clause to the batch insert.
    ///
    /// Conflicting rows are skipped; [`Self::returning_pk`] and [`Self::returning_entity`]
    /// return only the rows that were actually inserted.
    pub fn on_conflict_do_nothing(mut self, target: ConflictTarget) -> Self {
        self.on_conflict = Some(OnConflict {
            target,
            action: ConflictAction::DoNothing,
        });
        self
    }

    /// Add an `ON CONFLICT ... DO UPDATE SET "col" = EXCLUDED."col", ...` clause to the batch insert.
    ///
    /// `target` must be an explicit column list, partial-index target, or unique constraint name
    /// (`ConflictTarget::Any` returns [`Error::InvalidQuery`]). Every column in `update_columns`
    /// must be present in the [`Creatable`] `INSERT` column list (preventing `EXCLUDED` from
    /// silently overwriting omitted columns with column defaults or `NULL`); otherwise
    /// [`Error::InvalidQuery`] is returned.
    ///
    /// # Batch Duplicate Keys & `RETURNING` Order
    ///
    /// PostgreSQL does not allow a single `INSERT ... ON CONFLICT DO UPDATE` statement to affect
    /// the same target row more than once; duplicate conflict keys within the same batch fail
    /// with SQLSTATE `21000` (`SqlState::CARDINALITY_VIOLATION` — *"ON CONFLICT DO UPDATE command
    /// cannot affect row a second time"*). Deduplicate input rows by the conflict key before
    /// calling `insert_many` (`on_conflict_do_nothing` is unaffected). PostgreSQL also does not
    /// guarantee that `RETURNING` rows from a batch upsert match the input slice order.
    pub fn on_conflict_do_update<I, S>(mut self, target: ConflictTarget, update_columns: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: AsRef<str>,
    {
        let cols = update_columns
            .into_iter()
            .map(|s| s.as_ref().to_string())
            .collect();
        self.on_conflict = Some(OnConflict {
            target,
            action: ConflictAction::DoUpdate(cols),
        });
        self
    }

    /// 构建批量 VALUES 子句
    fn build_values_sql(&self) -> String {
        self.data
            .iter()
            .enumerate()
            .map(|(idx, item)| item.get_batch_insert_sql(idx))
            .collect::<Vec<_>>()
            .join(", ")
    }

    fn build_conflict_sql(&self, insert_columns: Option<&[String]>) -> Result<String, Error> {
        match &self.on_conflict {
            Some(conflict) => Ok(format!(" {}", conflict.to_sql(insert_columns)?)),
            None => Ok(String::new()),
        }
    }

    fn build_sql(&self, returning: Option<&str>) -> Result<Option<String>, Error> {
        if self.data.is_empty() {
            // Validate conflict clause even if `data` is empty so invalid configurations fail fast.
            self.build_conflict_sql(None)?;
            return Ok(None);
        }

        let columns = self.data[0].get_columns();
        let inserted_cols = if self.on_conflict.is_some() {
            Some(parse_insert_column_list(columns)?)
        } else {
            None
        };
        let conflict_sql = self.build_conflict_sql(inserted_cols.as_deref())?;
        let values_sql = self.build_values_sql();
        let returning_sql = match returning {
            Some(cols) => format!(" RETURNING {}", cols),
            None => String::new(),
        };

        Ok(Some(format!(
            "INSERT INTO {} {} VALUES {}{}{}",
            T::TABLE_NAME,
            columns,
            values_sql,
            conflict_sql,
            returning_sql
        )))
    }

    fn collect_values(&self) -> Vec<crate::Value> {
        let mut all_values = Vec::new();
        for (idx, item) in self.data.iter().enumerate() {
            all_values.extend(item.get_batch_values(idx));
        }
        all_values
    }

    /// 执行 INSERT 并返回主键列表
    ///
    /// 生成: `INSERT INTO table (cols) VALUES (v1), (v2), ...[ ON CONFLICT ...] RETURNING "pk_field"`
    pub async fn returning_pk<E: Executor>(self, executor: &E) -> Result<Vec<T::PrimaryKey>, Error>
    where
        T::PrimaryKey: for<'r> tokio_postgres::types::FromSql<'r>,
    {
        let pk_col = crate::conn::quote_pg_ident(T::PK_FIELD_NAME)?;
        let Some(sql) = self.build_sql(Some(&pk_col))? else {
            return Ok(Vec::new());
        };

        let prepared = super::PreparedParams::new(self.collect_values())?;
        let param_refs = prepared.as_params();

        let rows = executor.query(&sql, &param_refs).await?;
        let mut results = Vec::with_capacity(rows.len());
        for row in rows {
            results.push(row.try_get::<_, T::PrimaryKey>(0)?);
        }
        Ok(results)
    }

    /// 执行 INSERT 并返回完整实体列表
    ///
    /// 生成: `INSERT INTO table (cols) VALUES (v1), (v2), ...[ ON CONFLICT ...] RETURNING "col1", "col2", ...`
    pub async fn returning_entity<E: Executor>(self, executor: &E) -> Result<Vec<T>, Error>
    where
        T: Selectable,
    {
        let returning = returning_columns::<T>();
        let Some(sql) = self.build_sql(Some(&returning))? else {
            return Ok(Vec::new());
        };

        let prepared = super::PreparedParams::new(self.collect_values())?;
        let param_refs = prepared.as_params();

        let rows = executor.query(&sql, &param_refs).await?;
        let mut results = Vec::with_capacity(rows.len());
        for row in rows {
            results.push(T::from_row(&row)?);
        }
        Ok(results)
    }

    /// 执行 INSERT（不返回数据）
    ///
    /// 生成: `INSERT INTO table (cols) VALUES (v1), (v2), ...[ ON CONFLICT ...]`
    pub async fn execute<E: Executor>(self, executor: &E) -> Result<u64, Error> {
        let Some(sql) = self.build_sql(None)? else {
            return Ok(0);
        };

        let prepared = super::PreparedParams::new(self.collect_values())?;
        let param_refs = prepared.as_params();

        executor.execute(&sql, &param_refs).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{IntoValue, Value};

    struct DummyEntity;

    impl Selectable for DummyEntity {
        const COLUMN_NAMES: &'static [&'static str] = &["id", "email", "name"];

        fn from_row(_row: &crate::Row) -> Result<Self, Error> {
            Ok(Self)
        }
    }

    #[async_trait::async_trait]
    impl Domain for DummyEntity {
        const PK_FIELD_NAME: &'static str = "id";
        const TABLE_NAME: &'static str = "users";
        type PrimaryKey = i32;

        async fn save<E: Executor>(&self, _executor: &E) -> Result<(), Error> {
            Ok(())
        }
    }

    struct DummyCreate {
        email: String,
        name: String,
    }

    impl Creatable for DummyCreate {
        fn get_columns(&self) -> &str {
            "(\"email\",\"name\")"
        }

        fn get_insert_sql(&self) -> &str {
            "($1,$2)"
        }

        fn get_batch_insert_sql(&self, idx: usize) -> String {
            format!("(${},${})", idx * 2 + 1, idx * 2 + 2)
        }

        fn get_values(&self) -> Vec<Value> {
            vec![
                self.email.clone().into_value(),
                self.name.clone().into_value(),
            ]
        }

        fn get_batch_values(&self, _idx: usize) -> Vec<Value> {
            self.get_values()
        }
    }

    fn sample_create() -> DummyCreate {
        DummyCreate {
            email: "a@example.com".to_string(),
            name: "Alice".to_string(),
        }
    }

    #[test]
    fn test_insert_builder_on_conflict_sql_variants() {
        let sql_plain = InsertBuilder::<DummyEntity, _>::new(sample_create())
            .try_build_sql(None)
            .unwrap()
            .sql;
        assert_eq!(
            sql_plain,
            "INSERT INTO users (\"email\",\"name\") VALUES ($1,$2)"
        );

        let sql_any = InsertBuilder::<DummyEntity, _>::new(sample_create())
            .on_conflict_do_nothing(ConflictTarget::any())
            .try_build_sql(Some("\"id\""))
            .unwrap()
            .sql;
        assert_eq!(
            sql_any,
            "INSERT INTO users (\"email\",\"name\") VALUES ($1,$2) ON CONFLICT DO NOTHING RETURNING \"id\""
        );

        let sql_cols = InsertBuilder::<DummyEntity, _>::new(sample_create())
            .on_conflict_do_nothing(ConflictTarget::columns(["email"]))
            .try_build_sql(Some(&returning_columns::<DummyEntity>()))
            .unwrap()
            .sql;
        assert_eq!(
            sql_cols,
            "INSERT INTO users (\"email\",\"name\") VALUES ($1,$2) ON CONFLICT (\"email\") DO NOTHING RETURNING \"id\", \"email\", \"name\""
        );

        let sql_partial_upsert = InsertBuilder::<DummyEntity, _>::new(sample_create())
            .on_conflict_do_update(
                ConflictTarget::columns_where(["email"], "deleted_at IS NULL"),
                ["name"],
            )
            .try_build_sql(None)
            .unwrap()
            .sql;
        assert_eq!(
            sql_partial_upsert,
            "INSERT INTO users (\"email\",\"name\") VALUES ($1,$2) ON CONFLICT (\"email\") WHERE deleted_at IS NULL DO UPDATE SET \"name\" = EXCLUDED.\"name\""
        );

        let update_cols: &[&str] = &["name", "email"];
        let sql_constraint_upsert = InsertBuilder::<DummyEntity, _>::new(sample_create())
            .on_conflict_do_update(ConflictTarget::constraint("uq_users_email"), update_cols)
            .try_build_sql(Some("\"id\""))
            .unwrap()
            .sql;
        assert_eq!(
            sql_constraint_upsert,
            "INSERT INTO users (\"email\",\"name\") VALUES ($1,$2) ON CONFLICT ON CONSTRAINT \"uq_users_email\" DO UPDATE SET \"name\" = EXCLUDED.\"name\", \"email\" = EXCLUDED.\"email\" RETURNING \"id\""
        );
    }

    struct DummyWeirdCreate;

    impl Creatable for DummyWeirdCreate {
        fn get_columns(&self) -> &str {
            "(\"email\",\"weird\"\"col\")"
        }

        fn get_insert_sql(&self) -> &str {
            "($1,$2)"
        }

        fn get_batch_insert_sql(&self, idx: usize) -> String {
            format!("(${},${})", idx * 2 + 1, idx * 2 + 2)
        }

        fn get_values(&self) -> Vec<Value> {
            vec![
                "a@example.com".to_string().into_value(),
                "val".to_string().into_value(),
            ]
        }

        fn get_batch_values(&self, _idx: usize) -> Vec<Value> {
            self.get_values()
        }
    }

    #[test]
    fn test_on_conflict_identifier_quoting_and_validation() {
        // Double quotes in column/constraint names are escaped as ""
        let quoted = InsertBuilder::<DummyEntity, _>::new(DummyWeirdCreate)
            .on_conflict_do_update(
                ConflictTarget::constraint("bad\"name; DROP TABLE users;--"),
                ["weird\"col"],
            )
            .try_build_sql(None)
            .unwrap()
            .sql;
        assert!(quoted.contains("ON CONSTRAINT \"bad\"\"name; DROP TABLE users;--\""));
        assert!(quoted.contains("\"weird\"\"col\" = EXCLUDED.\"weird\"\"col\""));

        // update_columns must be a subset of INSERT columns so EXCLUDED cannot overwrite omitted
        // columns with defaults/NULL
        let err_omitted_col = InsertBuilder::<DummyEntity, _>::new(sample_create())
            .on_conflict_do_update(ConflictTarget::columns(["email"]), ["role"])
            .try_build_sql(None)
            .unwrap_err();
        assert!(matches!(err_omitted_col, Error::InvalidQuery(_)));
        assert!(err_omitted_col.to_string().contains("role"));

        let err_many_omitted_col = InsertManyBuilder::<DummyEntity, _>::new(vec![sample_create()])
            .on_conflict_do_update(ConflictTarget::columns(["email"]), ["role"])
            .build_sql(None)
            .unwrap_err();
        assert!(matches!(err_many_omitted_col, Error::InvalidQuery(_)));

        // ConflictTarget::Any with DO UPDATE is invalid in PostgreSQL
        let err_any_update = InsertBuilder::<DummyEntity, _>::new(sample_create())
            .on_conflict_do_update(ConflictTarget::Any, ["name"])
            .try_build_sql(None)
            .unwrap_err();
        assert!(matches!(err_any_update, Error::InvalidQuery(_)));

        // Empty update column list is invalid
        let err_empty_update = InsertBuilder::<DummyEntity, _>::new(sample_create())
            .on_conflict_do_update(ConflictTarget::columns(["email"]), Vec::<&str>::new())
            .try_build_sql(None)
            .unwrap_err();
        assert!(matches!(err_empty_update, Error::InvalidQuery(_)));

        // Empty conflict columns list is invalid
        let err_empty_cols = InsertBuilder::<DummyEntity, _>::new(sample_create())
            .on_conflict_do_nothing(ConflictTarget::columns(Vec::<&str>::new()))
            .try_build_sql(None)
            .unwrap_err();
        assert!(matches!(err_empty_cols, Error::InvalidQuery(_)));

        // Empty or NUL-containing WHERE predicate is invalid
        let err_empty_pred = InsertBuilder::<DummyEntity, _>::new(sample_create())
            .on_conflict_do_nothing(ConflictTarget::columns_where(["email"], "   "))
            .try_build_sql(None)
            .unwrap_err();
        assert!(matches!(err_empty_pred, Error::InvalidQuery(_)));

        let err_nul_pred = InsertBuilder::<DummyEntity, _>::new(sample_create())
            .on_conflict_do_nothing(ConflictTarget::columns_where(["email"], "a = 1\0"))
            .try_build_sql(None)
            .unwrap_err();
        assert!(matches!(err_nul_pred, Error::InvalidQuery(_)));

        // Empty or NUL identifier in constraint/column is rejected
        let err_empty_constraint = InsertBuilder::<DummyEntity, _>::new(sample_create())
            .on_conflict_do_nothing(ConflictTarget::constraint(""))
            .try_build_sql(None)
            .unwrap_err();
        assert!(matches!(err_empty_constraint, Error::InvalidQuery(_)));

        let err_nul_col = InsertBuilder::<DummyEntity, _>::new(sample_create())
            .on_conflict_do_update(ConflictTarget::columns(["email"]), ["bad\0col"])
            .try_build_sql(None)
            .unwrap_err();
        assert!(matches!(err_nul_col, Error::InvalidQuery(_)));
    }

    #[test]
    fn test_insert_many_on_conflict_sql_and_empty_validation() {
        let batch_sql = InsertManyBuilder::<DummyEntity, _>::new(vec![
            sample_create(),
            DummyCreate {
                email: "b@example.com".to_string(),
                name: "Bob".to_string(),
            },
        ])
        .on_conflict_do_update(ConflictTarget::columns(["email"]), ["name"])
        .build_sql(Some("\"id\""))
        .unwrap()
        .unwrap();
        assert_eq!(
            batch_sql,
            "INSERT INTO users (\"email\",\"name\") VALUES ($1,$2), ($3,$4) ON CONFLICT (\"email\") DO UPDATE SET \"name\" = EXCLUDED.\"name\" RETURNING \"id\""
        );

        // Empty batch still validates ON CONFLICT configuration
        let empty_invalid = InsertManyBuilder::<DummyEntity, DummyCreate>::new(vec![])
            .on_conflict_do_update(ConflictTarget::Any, ["name"])
            .build_sql(None)
            .unwrap_err();
        assert!(matches!(empty_invalid, Error::InvalidQuery(_)));

        // Empty batch with valid ON CONFLICT yields None (no query executed)
        let empty_valid = InsertManyBuilder::<DummyEntity, DummyCreate>::new(vec![])
            .on_conflict_do_nothing(ConflictTarget::Any)
            .build_sql(None)
            .unwrap();
        assert!(empty_valid.is_none());
    }

    struct DummyJob;

    impl Selectable for DummyJob {
        const COLUMN_NAMES: &'static [&'static str] = &["id", "name", "priority", "created_at"];

        fn from_row(_row: &crate::Row) -> Result<Self, Error> {
            Ok(Self)
        }
    }

    #[async_trait::async_trait]
    impl Domain for DummyJob {
        const PK_FIELD_NAME: &'static str = "id";
        const TABLE_NAME: &'static str = "jobs";
        type PrimaryKey = i32;

        async fn save<E: Executor>(&self, _executor: &E) -> Result<(), Error> {
            Ok(())
        }
    }

    struct DummyCreateJob {
        name: String,
        priority: i32,
    }

    impl Creatable for DummyCreateJob {
        fn get_columns(&self) -> &str {
            "(\"name\",\"priority\")"
        }

        fn get_insert_sql(&self) -> &str {
            "($1,$2)"
        }

        fn get_batch_insert_sql(&self, idx: usize) -> String {
            format!("(${},${})", idx * 2 + 1, idx * 2 + 2)
        }

        fn get_values(&self) -> Vec<Value> {
            vec![self.name.clone().into_value(), self.priority.into_value()]
        }

        fn get_batch_values(&self, _idx: usize) -> Vec<Value> {
            self.get_values()
        }
    }

    #[test]
    fn test_insert_builder_set_raw_append_override_and_renumber() {
        let priority_field: Field<i32> = Field::new("priority", "jobs", false);
        let created_at_field: Field<String> = Field::new("created_at", "jobs", false);
        let note_field: Field<String> = Field::new("note", "jobs", false);

        // Append new columns (now() and parameterized CASE)
        let appended = InsertBuilder::<DummyJob, _>::new(DummyCreateJob {
            name: "alpha".to_string(),
            priority: 1,
        })
        .set_raw(created_at_field, "now()", vec![])
        .set_raw(
            note_field,
            "CASE WHEN {} THEN {} ELSE 'std' END",
            vec![true.into_value(), "vip".to_string().into_value()],
        )
        .try_build_sql(Some("\"id\""))
        .unwrap();
        assert_eq!(
            appended.sql,
            "INSERT INTO jobs (\"name\", \"priority\", \"created_at\", \"note\") VALUES ($1, $2, (now()), (CASE WHEN $3 THEN $4 ELSE 'std' END)) RETURNING \"id\""
        );
        assert_eq!(appended.values.len(), 4);

        // Override existing Creatable column ("priority") in-place without duplicating column name
        let overridden = InsertBuilder::<DummyJob, _>::new(DummyCreateJob {
            name: "beta".to_string(),
            priority: 0,
        })
        .set_raw(
            priority_field,
            "CASE WHEN $1 THEN $2 ELSE 1 END",
            vec![true.into_value(), 10i32.into_value()],
        )
        .set_raw(created_at_field, "now()", vec![])
        .try_build_sql(None)
        .unwrap();
        assert_eq!(
            overridden.sql,
            "INSERT INTO jobs (\"name\", \"priority\", \"created_at\") VALUES ($1, (CASE WHEN $2 THEN $3 ELSE 1 END), (now()))"
        );
        assert_eq!(overridden.values.len(), 3);

        // set_raw composes with ON CONFLICT DO NOTHING and DO UPDATE, and set_raw-added columns
        // satisfy the update_columns subset validation.
        let updated_at_field: Field<String> = Field::new("updated_at", "jobs", false);
        let raw_do_nothing = InsertBuilder::<DummyJob, _>::new(DummyCreateJob {
            name: "gamma".to_string(),
            priority: 1,
        })
        .set_raw(updated_at_field, "now()", vec![])
        .on_conflict_do_nothing(ConflictTarget::columns(["name"]))
        .try_build_sql(Some("\"id\""))
        .unwrap();
        assert_eq!(
            raw_do_nothing.sql,
            "INSERT INTO jobs (\"name\", \"priority\", \"updated_at\") VALUES ($1, $2, (now())) ON CONFLICT (\"name\") DO NOTHING RETURNING \"id\""
        );

        let raw_do_update = InsertBuilder::<DummyJob, _>::new(DummyCreateJob {
            name: "gamma".to_string(),
            priority: 2,
        })
        .set_raw(updated_at_field, "now()", vec![])
        .on_conflict_do_update(
            ConflictTarget::columns(["name"]),
            ["priority", "updated_at"],
        )
        .try_build_sql(Some("\"id\""))
        .unwrap();
        assert_eq!(
            raw_do_update.sql,
            "INSERT INTO jobs (\"name\", \"priority\", \"updated_at\") VALUES ($1, $2, (now())) ON CONFLICT (\"name\") DO UPDATE SET \"priority\" = EXCLUDED.\"priority\", \"updated_at\" = EXCLUDED.\"updated_at\" RETURNING \"id\""
        );

        // Placeholder mismatch or comment/unbalanced-paren injection returns InvalidQuery
        let invalid = InsertBuilder::<DummyJob, _>::new(DummyCreateJob {
            name: "bad".to_string(),
            priority: 1,
        })
        .set_raw(created_at_field, "now() + {}", vec![])
        .try_build_sql(None);
        assert!(matches!(invalid, Err(Error::InvalidQuery(_))));

        let invalid_comment = InsertBuilder::<DummyJob, _>::new(DummyCreateJob {
            name: "bad".to_string(),
            priority: 1,
        })
        .set_raw(created_at_field, "now() -- comment", vec![])
        .try_build_sql(None);
        assert!(matches!(invalid_comment, Err(Error::InvalidQuery(_))));
    }
}
