use std::collections::HashSet;
use std::marker::PhantomData;

use crate::{Domain, Executor, Expression, Field, FieldInfo, Selectable, SqlResult, Value};

use super::{IntoOrderByExpr, JoinClause, JoinType, OrderByExpr};

/// A column expression in a `SELECT` projection list, optionally aliased with `AS "alias"`.
///
/// Use with [`SelectBuilder::select_column`], [`SelectBuilder::select_column_as`], or
/// [`SelectBuilder::select_columns`] to project columns from both the primary table and
/// joined tables into a [`Selectable`] DTO (via [`SelectBuilder::returning`]).
///
/// # Note on type safety
///
/// [`SelectBuilder::try_build`] validates that every column name required by `Returning` is
/// present in the explicit projection list and that output column names are unique, but Rust
/// cannot verify at compile time that each aliased column's SQL type matches the corresponding
/// field type on a custom `Selectable` DTO. For complex multi-table JOINs, aggregate
/// projections, window functions, CTEs, or `HAVING` clauses, prefer [`crate::sql`] (`#[sql]`)
/// with a `#[derive(Selectable)]` DTO.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SelectColumn {
    field: FieldInfo,
    alias: Option<String>,
}

impl SelectColumn {
    /// Select `field` under its own column name.
    pub fn new<F: Into<FieldInfo>>(field: F) -> Self {
        Self {
            field: field.into(),
            alias: None,
        }
    }

    /// Select `field` under an explicit output alias (`AS "alias"`).
    pub fn with_alias<F: Into<FieldInfo>>(field: F, alias: impl Into<String>) -> Self {
        Self {
            field: field.into(),
            alias: Some(alias.into()),
        }
    }

    /// Attach or replace the output alias (`AS "alias"`).
    pub fn as_alias(mut self, alias: impl Into<String>) -> Self {
        self.alias = Some(alias.into());
        self
    }

    /// Return the underlying [`FieldInfo`].
    pub fn field(&self) -> FieldInfo {
        self.field
    }

    /// Return the resulting column name in the query output (the alias if set, otherwise the
    /// column's own name).
    pub fn output_name(&self) -> &str {
        self.alias.as_deref().unwrap_or(self.field.name)
    }

    fn try_to_sql(
        &self,
        use_qualified: bool,
        scope: Option<&RelationScope>,
    ) -> Result<String, crate::Error> {
        let col_sql = self.field.try_format_sql(use_qualified, scope)?;
        match &self.alias {
            Some(alias) => {
                let quoted = crate::conn::quote_pg_ident(alias)?;
                Ok(format!("{} AS {}", col_sql, quoted))
            }
            None => Ok(col_sql),
        }
    }

    fn to_sql_unchecked(&self, use_qualified: bool, scope: Option<&RelationScope>) -> String {
        self.try_to_sql(use_qualified, scope).unwrap_or_else(|err| {
            panic!(
                "invalid select column in SelectBuilder::build(): {err}; \
                     use try_build() to handle errors without panicking"
            )
        })
    }
}

impl<T> From<Field<T>> for SelectColumn {
    fn from(field: Field<T>) -> Self {
        SelectColumn::new(field.info())
    }
}

impl<T> From<&Field<T>> for SelectColumn {
    fn from(field: &Field<T>) -> Self {
        SelectColumn::new(field.info())
    }
}

impl From<FieldInfo> for SelectColumn {
    fn from(field: FieldInfo) -> Self {
        SelectColumn::new(field)
    }
}

/// DISTINCT 类型
#[derive(Debug, Clone)]
pub enum DistinctMode {
    /// 不使用 DISTINCT
    None,
    /// DISTINCT（对所有返回列去重）
    All,
    /// DISTINCT ON (PostgreSQL 特定语法)
    On(Vec<FieldInfo>),
}

/// Row-level lock strength for PostgreSQL `SELECT ... FOR ...` clauses.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RowLockStrength {
    /// `FOR UPDATE`: strongest row lock; blocks concurrent updates, deletes, and all `FOR ...` locks.
    Update,
    /// `FOR NO KEY UPDATE`: blocks concurrent updates/deletes and `FOR UPDATE`/`FOR NO KEY UPDATE`/`FOR SHARE`,
    /// while allowing concurrent `FOR KEY SHARE`.
    NoKeyUpdate,
    /// `FOR SHARE`: shared lock; allows concurrent `FOR SHARE` and `FOR KEY SHARE`, blocks updates and deletes.
    Share,
    /// `FOR KEY SHARE`: weakest row lock; allows concurrent `FOR NO KEY UPDATE` and `FOR KEY SHARE`,
    /// blocks deletes and updates to key columns.
    KeyShare,
}

impl RowLockStrength {
    fn to_sql(self) -> &'static str {
        match self {
            RowLockStrength::Update => "FOR UPDATE",
            RowLockStrength::NoKeyUpdate => "FOR NO KEY UPDATE",
            RowLockStrength::Share => "FOR SHARE",
            RowLockStrength::KeyShare => "FOR KEY SHARE",
        }
    }
}

/// Wait behavior when a row selected for locking is already locked by another transaction.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum RowLockWait {
    /// Block until the conflicting lock is released (PostgreSQL default).
    #[default]
    Wait,
    /// Fail immediately with PostgreSQL `LOCK_NOT_AVAILABLE` (`55P03`) if a row cannot be locked (`NOWAIT`).
    NoWait,
    /// Skip any rows currently locked by another transaction (`SKIP LOCKED`).
    SkipLocked,
}

impl RowLockWait {
    fn to_sql_suffix(self) -> &'static str {
        match self {
            RowLockWait::Wait => "",
            RowLockWait::NoWait => " NOWAIT",
            RowLockWait::SkipLocked => " SKIP LOCKED",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct RowLock {
    strength: RowLockStrength,
    wait: RowLockWait,
    /// Explicit `OF` relation names; `None` defaults to the primary table (`T::TABLE_NAME`).
    of_tables: Option<Vec<String>>,
}

/// Split a `FROM` / `JOIN` table expression into whitespace-separated tokens, keeping
/// double-quoted identifiers (which may contain whitespace or escaped `""` quotes) intact.
fn relation_tokens(table_expr: &str) -> Vec<&str> {
    let bytes = table_expr.as_bytes();
    let len = bytes.len();
    let mut tokens = Vec::new();
    let mut i = 0;

    while i < len {
        while i < len && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        if i >= len {
            break;
        }
        let tok_start = i;
        while i < len && !bytes[i].is_ascii_whitespace() {
            if bytes[i] == b'"' {
                i += 1;
                while i < len {
                    if bytes[i] == b'"' {
                        i += 1;
                        if i < len && bytes[i] == b'"' {
                            i += 1;
                            continue;
                        }
                        break;
                    }
                    i += 1;
                }
            } else {
                i += 1;
            }
        }
        tokens.push(&table_expr[tok_start..i]);
    }

    tokens
}

/// Split a relation token into its schema prefix (if any) and its name at the last `.` outside
/// double quotes (`public.jobs` -> (`Some("public")`, `jobs`), `public."my.table"` ->
/// (`Some("public")`, `"my.table"`)).
fn split_schema(token: &str) -> (Option<&str>, &str) {
    let tok_bytes = token.as_bytes();
    let tok_len = tok_bytes.len();
    let mut j = 0;
    let mut after_last_dot = 0;
    while j < tok_len {
        if tok_bytes[j] == b'"' {
            j += 1;
            while j < tok_len {
                if tok_bytes[j] == b'"' {
                    j += 1;
                    if j < tok_len && tok_bytes[j] == b'"' {
                        j += 1;
                        continue;
                    }
                    break;
                }
                j += 1;
            }
        } else if tok_bytes[j] == b'.' {
            j += 1;
            after_last_dot = j;
        } else {
            j += 1;
        }
    }

    if after_last_dot == 0 {
        (None, token)
    } else {
        (Some(&token[..after_last_dot - 1]), &token[after_last_dot..])
    }
}

/// Strip any schema prefix from a relation token (`public.jobs` -> `jobs`).
fn strip_schema(token: &str) -> &str {
    split_schema(token).1
}

/// Extract the relation reference name (alias if present, otherwise unqualified table name)
/// from a `FROM` / `JOIN` table expression, respecting double-quoted PostgreSQL identifiers
/// that may contain whitespace, dots, or escaped `""` quotes (e.g. `"jobs"`, `"public.jobs"`,
/// `"jobs j"`, `"public.jobs AS j"`, `"\"my table\""`, `"public.\"my.table\""`, or
/// `"\"my schema\".\"my table\" AS \"my alias\""`).
fn effective_relation_name(table_expr: &str) -> &str {
    match relation_tokens(table_expr).last() {
        Some(last_token) => strip_schema(last_token),
        None => "",
    }
}

/// Whether `token` is a single SQL identifier: a double-quoted identifier, or an unquoted one
/// made of letters, digits, `_`, and `$` that does not start with a digit or `$`.
fn is_identifier_token(token: &str) -> bool {
    if token.len() >= 2 && token.starts_with('"') && token.ends_with('"') {
        return true;
    }
    let mut chars = token.chars();
    matches!(chars.next(), Some(c) if c.is_alphabetic() || c == '_')
        && chars.all(|c| c.is_alphanumeric() || c == '_' || c == '$')
}

/// Whether `token` is a plain, optionally schema-qualified, table name.
fn is_table_token(token: &str) -> bool {
    let (schema, name) = split_schema(token);
    is_identifier_token(name) && schema.is_none_or(|schema| !schema.is_empty())
}

/// Split a `JOIN` table expression into the table it reads and its inline alias, if any.
///
/// Only `table alias` and `table AS alias` (optionally after `ONLY`) are recognized, e.g.
/// `"projects p"` / `"public.projects AS p"` -> (`projects` / `public.projects`, `Some("p")`).
/// Anything else (`projects * p`, `projects AS p (a, b)`, a subquery) is returned whole with no
/// alias.
fn split_inline_alias(table_expr: &str) -> (&str, Option<&str>) {
    let mut tokens = relation_tokens(table_expr);
    if tokens.len() > 1 && tokens[0].eq_ignore_ascii_case("only") {
        tokens.remove(0);
    }
    match tokens.as_slice() {
        [table, alias] if is_table_token(table) && is_identifier_token(alias) => {
            (*table, Some(*alias))
        }
        [table, keyword, alias]
            if keyword.eq_ignore_ascii_case("as")
                && is_table_token(table)
                && is_identifier_token(alias) =>
        {
            (*table, Some(*alias))
        }
        [table] => (*table, None),
        _ => (table_expr.trim(), None),
    }
}

/// Normalize a PostgreSQL relation identifier from a `FROM` / `JOIN` clause for comparison:
/// unquoted identifiers fold to ASCII lowercase; double-quoted identifiers preserve case.
fn normalize_relation_name(name: &str) -> String {
    let trimmed = name.trim();
    if trimmed.len() >= 2 && trimmed.starts_with('"') && trimmed.ends_with('"') {
        trimmed[1..trimmed.len() - 1].replace("\"\"", "\"")
    } else {
        trimmed.to_ascii_lowercase()
    }
}

/// The table a column or `FROM` / `JOIN` entry reads, split into normalized schema and name
/// (`App.Projects` -> (`Some("app")`, `projects`)).
#[derive(Debug, Clone, PartialEq, Eq)]
struct TableKey {
    schema: Option<String>,
    name: String,
}

impl TableKey {
    fn parse(table: &str) -> Self {
        let (schema, name) = split_schema(table.trim());
        Self {
            schema: schema.map(normalize_relation_name),
            name: normalize_relation_name(name),
        }
    }

    /// Whether both references may name the same table: the names match and, when both are
    /// schema-qualified, so do the schemas (`users` may be `app.users` or `audit.users`).
    fn may_match(&self, other: &TableKey) -> bool {
        self.name == other.name
            && match (&self.schema, &other.schema) {
                (Some(a), Some(b)) => a == b,
                _ => true,
            }
    }
}

/// How unaliased column references resolve in a table-qualified `SELECT` (one with JOINs or
/// a primary-table alias).
///
/// A column whose table matches exactly one `FROM` / `JOIN` entry resolves to that entry's
/// alias, or renders as `<table>."col"` when the entry has none; a column whose table matches
/// more than one entry is ambiguous, so it must name its relation with [`Field::aliased`].
#[derive(Debug, Default)]
pub(crate) struct RelationScope {
    entries: Vec<ScopeEntry>,
}

#[derive(Debug)]
struct ScopeEntry {
    table: TableKey,
    /// Alias as it must be written in SQL (quoted for `.alias()` / `join_as`, verbatim for an
    /// inline alias).
    alias: Option<String>,
}

impl RelationScope {
    /// Render an unaliased `field` as a qualified column reference.
    pub(crate) fn qualify(&self, field: &FieldInfo) -> Result<String, crate::Error> {
        let key = TableKey::parse(field.table);
        let mut matches = self
            .entries
            .iter()
            .filter(|entry| entry.table.may_match(&key));
        match (matches.next(), matches.next()) {
            (Some(_), Some(_)) => Err(crate::Error::InvalidQuery(format!(
                "column \"{}\" of table '{}' is ambiguous because the table appears more than \
                 once in FROM/JOIN; reference it with .aliased(\"<alias>\") (give the primary \
                 table an alias with .alias(...) first if needed)",
                field.name, field.table
            ))),
            (
                Some(ScopeEntry {
                    alias: Some(alias), ..
                }),
                None,
            ) => Ok(format!("{}.\"{}\"", alias, field.name)),
            _ => Ok(field.qualified_name()),
        }
    }
}

impl RowLock {
    fn to_sql(&self, default_of_target: &str) -> Result<String, crate::Error> {
        let of_clause = match &self.of_tables {
            None => default_of_target.to_string(),
            Some(tables) => {
                if tables.is_empty() {
                    return Err(crate::Error::InvalidQuery(
                        "row-level locking OF clause requires at least one table name".to_string(),
                    ));
                }
                let mut quoted = Vec::with_capacity(tables.len());
                for table in tables {
                    quoted.push(crate::conn::quote_pg_ident(table)?);
                }
                quoted.join(", ")
            }
        };
        Ok(format!(
            "{} OF {}{}",
            self.strength.to_sql(),
            of_clause,
            self.wait.to_sql_suffix()
        ))
    }

    fn to_sql_unchecked(&self, default_of_target: &str) -> String {
        let of_clause = match &self.of_tables {
            Some(tables) if !tables.is_empty() => tables
                .iter()
                .map(|t| format!("\"{}\"", t.replace('"', "\"\"")))
                .collect::<Vec<_>>()
                .join(", "),
            // Never silently drop row locking in unchecked `build()` if an empty `OF` list
            // was passed; fall back to locking the primary table (matching `.lock()`).
            _ => default_of_target.to_string(),
        };
        format!(
            "{} OF {}{}",
            self.strength.to_sql(),
            of_clause,
            self.wait.to_sql_suffix()
        )
    }
}

/// Type-safe `SELECT` query builder.
///
/// Supports single-table queries, `INNER`/`LEFT`/`RIGHT` JOINs with table aliases and
/// multi-column `ON` predicates ([`Field::eq_col`]), automatic table qualification when JOINs
/// or a primary alias are present, explicit joined-column projections ([`Self::select_column`],
/// [`Self::select_column_as`]), `DISTINCT` / `DISTINCT ON`, `GROUP BY`, `ORDER BY`,
/// parameterized `LIMIT`/`OFFSET`, `count()` / `exists()`, and PostgreSQL row-level locking.
///
/// # When to use `#[sql]` instead
///
/// `SelectBuilder` intentionally covers common single-table and straightforward multi-table
/// JOIN queries cleanly. For queries that cannot be expressed cleanly and type-safely through
/// `SelectBuilder` — such as complex multi-table JOIN graphs, aggregate projections
/// (`SUM`/`COUNT`/`AVG` columns), `HAVING`, window functions, CTEs (`WITH`), or projections
/// where you want full SQL control paired with a `#[derive(Selectable)]` DTO — use
/// [`crate::sql`] (`#[sql]`) instead.
///
/// # Example
/// ```ignore
/// let rows = Order::select()
///     .alias("o")
///     .join_table_as::<User>("u", Order::COLUMNS.user_id.aliased("o").eq_col(User::COLUMNS.id.aliased("u")))
///     .select_column_as(Order::COLUMNS.id.aliased("o"), "order_id")
///     .select_column_as(User::COLUMNS.name.aliased("u"), "user_name")
///     .filter(Order::COLUMNS.total.aliased("o").gt(100))
///     .order_by(Order::COLUMNS.id.aliased("o").desc())
///     .returning::<OrderWithUser>()
///     .all(&pool)
///     .await?;
/// ```
#[derive(Debug)]
pub struct SelectBuilder<CoreDomain: Domain, Returning: Selectable = CoreDomain> {
    table_alias: Option<String>,
    select_columns: Vec<SelectColumn>,
    filter_expr: Option<Expression>,
    order_by: Vec<OrderByExpr>,
    limit: Option<usize>,
    offset: Option<usize>,
    group_by: Vec<FieldInfo>,
    joins: Vec<JoinClause>,
    distinct: DistinctMode,
    row_lock: Option<RowLock>,
    _phantom: PhantomData<CoreDomain>,
    _returning_phantom: PhantomData<Returning>,
}

impl<T: Domain> Default for SelectBuilder<T, T> {
    fn default() -> Self {
        Self::new()
    }
}

impl<T: Domain> SelectBuilder<T, T> {
    /// 创建新的查询构建器
    pub fn new() -> SelectBuilder<T, T> {
        SelectBuilder {
            table_alias: None,
            select_columns: Vec::new(),
            filter_expr: None,
            order_by: Vec::new(),
            limit: None,
            offset: None,
            group_by: Vec::new(),
            joins: Vec::new(),
            distinct: DistinctMode::None,
            row_lock: None,
            _phantom: PhantomData,
            _returning_phantom: PhantomData,
        }
    }
}

impl<T: Domain, Returning: Selectable> SelectBuilder<T, Returning> {
    pub fn returning<R: Selectable>(self) -> SelectBuilder<T, R> {
        SelectBuilder::<T, R> {
            table_alias: self.table_alias,
            select_columns: self.select_columns,
            filter_expr: self.filter_expr,
            order_by: self.order_by,
            limit: self.limit,
            offset: self.offset,
            group_by: self.group_by,
            joins: self.joins,
            distinct: self.distinct,
            row_lock: self.row_lock,
            _phantom: self._phantom,
            _returning_phantom: PhantomData,
        }
    }

    /// Assign a SQL alias to the primary `FROM` table (`FROM <table> AS "<alias>"`).
    ///
    /// Useful for self-joins and concise multi-table queries. When set, column references
    /// throughout `SELECT`, `ON`, `WHERE`, `GROUP BY`, `ORDER BY`, and `DISTINCT ON` are
    /// automatically table-qualified, and unaliased fields belonging to `T::TABLE_NAME`
    /// resolve to `"<alias>"` unless the same table is joined again (see
    /// [Column resolution](Self::join#column-resolution)). Default row locks (`for_update()`)
    /// also target `"<alias>"`.
    ///
    /// Empty or NUL-containing aliases are rejected with [`crate::Error::InvalidQuery`] in
    /// [`Self::try_build`] / query execution.
    pub fn alias(mut self, alias: impl Into<String>) -> Self {
        self.table_alias = Some(alias.into());
        self
    }

    /// Append a column to the explicit `SELECT` projection list.
    ///
    /// By default, `SelectBuilder` selects `Returning::COLUMN_NAMES` from the primary table
    /// (automatically table-qualified when JOINs or a primary alias are present). Call
    /// [`Self::select_column`], [`Self::select_column_as`], or [`Self::select_columns`]
    /// together with [`Self::returning`] to project columns from joined tables as well.
    ///
    /// Note: Rust cannot statically verify that each projected column's SQL type matches the
    /// target [`Selectable`] DTO field type (only column name presence and uniqueness are
    /// checked in [`Self::try_build`]). For complex multi-table projections, aggregates, or
    /// window functions, prefer [`crate::sql`] (`#[sql]`).
    pub fn select_column<C: Into<SelectColumn>>(mut self, column: C) -> Self {
        self.select_columns.push(column.into());
        self
    }

    /// Append a column with an explicit output alias (`AS "alias"`) to the `SELECT` projection
    /// list.
    ///
    /// Shorthand for `.select_column(SelectColumn::with_alias(field, alias))`.
    ///
    /// Like [`Self::select_column`], this does not check that the column's SQL type matches the
    /// `Returning` DTO field it feeds; a mismatch surfaces as a `FromSql` error when the row is
    /// decoded at runtime.
    pub fn select_column_as<F: Into<FieldInfo>>(
        mut self,
        field: F,
        alias: impl Into<String>,
    ) -> Self {
        self.select_columns
            .push(SelectColumn::with_alias(field, alias));
        self
    }

    /// Append multiple columns to the explicit `SELECT` projection list.
    ///
    /// Like [`Self::select_column`], this does not check that each column's SQL type matches
    /// the `Returning` DTO field it feeds; a mismatch surfaces as a `FromSql` error when the row
    /// is decoded at runtime.
    pub fn select_columns<I, C>(mut self, columns: I) -> Self
    where
        I: IntoIterator<Item = C>,
        C: Into<SelectColumn>,
    {
        self.select_columns
            .extend(columns.into_iter().map(Into::into));
        self
    }

    /// 添加 WHERE 条件
    ///
    /// 多次调用会用 AND 组合条件
    pub fn filter(mut self, expr: Expression) -> Self {
        self.filter_expr = match self.filter_expr {
            Some(existing) => Some(existing & expr),
            None => Some(expr),
        };
        self
    }

    /// 添加 ORDER BY 子句
    ///
    /// 支持多种用法:
    /// - `.order_by(field)` - 字段默认升序
    /// - `.order_by(field.asc())` - 字段显式升序
    /// - `.order_by(field.desc())` - 字段显式降序
    /// - `.order_by(random())` - 随机排序
    ///
    /// # Example
    /// ```ignore
    /// use conservator::builder::random;
    ///
    /// User::select()
    ///     .order_by(User::COLUMNS.score.desc())
    ///     .order_by(User::COLUMNS.name)  // 默认升序
    ///     .all(&pool)
    ///     .await?;
    ///
    /// // 随机排序
    /// Novel::select()
    ///     .order_by(random())
    ///     .limit(10)
    ///     .all(&pool)
    ///     .await?;
    /// ```
    pub fn order_by<F: IntoOrderByExpr>(mut self, expr: F) -> Self {
        self.order_by.push(expr.into_order_by_expr());
        self
    }

    /// 设置 LIMIT
    pub fn limit(mut self, limit: usize) -> Self {
        self.limit = Some(limit);
        self
    }

    /// 设置 OFFSET
    pub fn offset(mut self, offset: usize) -> Self {
        self.offset = Some(offset);
        self
    }

    /// 添加 GROUP BY 子句
    pub fn group_by<F>(mut self, field: F) -> Self
    where
        F: Into<FieldInfo>,
    {
        self.group_by.push(field.into());
        self
    }

    /// Add an `INNER JOIN <table> ON <on>` clause.
    ///
    /// Prefer [`Self::join_table`] (`.join_table::<J>(on)`), which takes the table name from
    /// the [`Domain`] type. `table` is spliced into the SQL verbatim, so it must be a
    /// `&'static str` (a literal or constant), never a runtime string. It may carry an inline
    /// alias (`"projects p"` / `"projects AS p"`); [`Self::join_as`] is the explicit form.
    ///
    /// When any JOIN is present, `SelectBuilder` automatically qualifies columns in `SELECT`,
    /// `ON`, `WHERE`, `GROUP BY`, `ORDER BY`, and `DISTINCT ON` with their table name or alias
    /// to prevent PostgreSQL `column reference "..." is ambiguous` errors.
    ///
    /// Build `on` with [`Field::eq_col`] and compose multi-column join keys or extra predicates
    /// with `&` / `|`:
    /// ```ignore
    /// Order::select()
    ///     .join_table::<User>(
    ///         Order::COLUMNS.user_id.eq_col(User::COLUMNS.id)
    ///             & Order::COLUMNS.tenant_id.eq_col(User::COLUMNS.tenant_id),
    ///     )
    /// ```
    ///
    /// # Column resolution
    ///
    /// A field qualified with [`Field::aliased`] always renders as `"<alias>"."col"`. An
    /// unaliased field resolves by its table:
    ///
    /// - if the table appears once in `FROM` / `JOIN`, the field uses that entry's alias
    ///   ([`Self::alias`], `join_as(...)`, or an inline alias such as `join("projects p", ...)`),
    ///   or the table name when the entry has no alias;
    /// - if the table appears more than once (a self-join, or the same table joined twice),
    ///   the reference is ambiguous and [`Self::try_build`] returns
    ///   [`crate::Error::InvalidQuery`]: qualify every column of that table with
    ///   [`Field::aliased`], giving the primary table an alias with [`Self::alias`] if needed.
    ///   Inline aliases are rejected for such a table; use `join_as(...)` instead.
    ///
    /// Tables are compared by name and, when both sides are schema-qualified, by schema too:
    /// `app.users` and `audit.users` are different tables, while an unqualified `users` may be
    /// either of them.
    ///
    /// Only the inline alias forms `table alias` and `table AS alias` are recognized. For other
    /// forms (`projects * p`, `projects AS p (a, b)`, a subquery), use `join_as(...)` and qualify
    /// the columns with [`Field::aliased`]. An inline alias follows SQL identifier folding:
    /// `join("projects P", ...)` is referenced as `p`. Every [`Field::aliased`] name and row-lock
    /// target must match a table or alias in `FROM` / `JOIN` exactly, or [`Self::try_build`]
    /// returns [`crate::Error::InvalidQuery`].
    ///
    /// [`Expression::raw`] fragments are emitted verbatim and are never qualified: write the
    /// relation into the fragment yourself (for example `"o"."status"`), or PostgreSQL reports
    /// `column reference "..." is ambiguous` when several joined tables share the column name.
    ///
    /// For complex multi-table JOINs (aggregates, window functions, CTEs, `HAVING`, or
    /// arbitrary expressions), use [`crate::sql`] (`#[sql]`) instead.
    pub fn join(mut self, table: &'static str, on: Expression) -> Self {
        self.joins.push(JoinClause {
            join_type: JoinType::Inner,
            table,
            alias: None,
            on,
        });
        self
    }

    /// Add an `INNER JOIN <table> AS "<alias>" ON <on>` clause.
    ///
    /// Prefer [`Self::join_table_as`] (`.join_table_as::<J>(alias, on)`). `table` must be a
    /// `&'static str` naming the table without an alias; see [`Self::join`] for how columns
    /// resolve. Pair with [`Field::aliased`] or `<Entity>::COLUMNS.aliased("<alias>")` to
    /// reference columns from the aliased relation in `ON`, `WHERE`, `SELECT`, `ORDER BY`,
    /// `GROUP BY`, and `DISTINCT ON`.
    pub fn join_as(
        mut self,
        table: &'static str,
        alias: impl Into<String>,
        on: Expression,
    ) -> Self {
        self.joins.push(JoinClause {
            join_type: JoinType::Inner,
            table,
            alias: Some(alias.into()),
            on,
        });
        self
    }

    /// Add an `INNER JOIN <J::TABLE_NAME> ON <on>` clause for another [`Domain`] type.
    pub fn join_table<J: Domain>(self, on: Expression) -> Self {
        self.join(J::TABLE_NAME, on)
    }

    /// Add an `INNER JOIN <J::TABLE_NAME> AS "<alias>" ON <on>` clause for another [`Domain`] type.
    pub fn join_table_as<J: Domain>(self, alias: impl Into<String>, on: Expression) -> Self {
        self.join_as(J::TABLE_NAME, alias, on)
    }

    /// Add a `LEFT JOIN <table> ON <on>` clause.
    ///
    /// Prefer [`Self::left_join_table`]. `table` must be a `&'static str`; see [`Self::join`]
    /// for inline aliases, column resolution, and when to prefer `#[sql]`.
    pub fn left_join(mut self, table: &'static str, on: Expression) -> Self {
        self.joins.push(JoinClause {
            join_type: JoinType::Left,
            table,
            alias: None,
            on,
        });
        self
    }

    /// Add a `LEFT JOIN <table> AS "<alias>" ON <on>` clause.
    ///
    /// Prefer [`Self::left_join_table_as`]. `table` must be a `&'static str` naming the table
    /// without an alias; see [`Self::join`] for column resolution.
    pub fn left_join_as(
        mut self,
        table: &'static str,
        alias: impl Into<String>,
        on: Expression,
    ) -> Self {
        self.joins.push(JoinClause {
            join_type: JoinType::Left,
            table,
            alias: Some(alias.into()),
            on,
        });
        self
    }

    /// Add a `LEFT JOIN <J::TABLE_NAME> ON <on>` clause for another [`Domain`] type.
    pub fn left_join_table<J: Domain>(self, on: Expression) -> Self {
        self.left_join(J::TABLE_NAME, on)
    }

    /// Add a `LEFT JOIN <J::TABLE_NAME> AS "<alias>" ON <on>` clause for another [`Domain`] type.
    pub fn left_join_table_as<J: Domain>(self, alias: impl Into<String>, on: Expression) -> Self {
        self.left_join_as(J::TABLE_NAME, alias, on)
    }

    /// Add a `RIGHT JOIN <table> ON <on>` clause.
    ///
    /// Prefer [`Self::right_join_table`]. `table` must be a `&'static str`; see [`Self::join`]
    /// for inline aliases, column resolution, and when to prefer `#[sql]`.
    pub fn right_join(mut self, table: &'static str, on: Expression) -> Self {
        self.joins.push(JoinClause {
            join_type: JoinType::Right,
            table,
            alias: None,
            on,
        });
        self
    }

    /// Add a `RIGHT JOIN <table> AS "<alias>" ON <on>` clause.
    ///
    /// Prefer [`Self::right_join_table_as`]. `table` must be a `&'static str` naming the table
    /// without an alias; see [`Self::join`] for column resolution.
    pub fn right_join_as(
        mut self,
        table: &'static str,
        alias: impl Into<String>,
        on: Expression,
    ) -> Self {
        self.joins.push(JoinClause {
            join_type: JoinType::Right,
            table,
            alias: Some(alias.into()),
            on,
        });
        self
    }

    /// Add a `RIGHT JOIN <J::TABLE_NAME> ON <on>` clause for another [`Domain`] type.
    pub fn right_join_table<J: Domain>(self, on: Expression) -> Self {
        self.right_join(J::TABLE_NAME, on)
    }

    /// Add a `RIGHT JOIN <J::TABLE_NAME> AS "<alias>" ON <on>` clause for another [`Domain`] type.
    pub fn right_join_table_as<J: Domain>(self, alias: impl Into<String>, on: Expression) -> Self {
        self.right_join_as(J::TABLE_NAME, alias, on)
    }

    /// 启用 DISTINCT，对所有返回列去重
    ///
    /// # Example
    /// ```ignore
    /// // 对所有列去重
    /// let users = User::select()
    ///     .distinct()
    ///     .all(&pool)
    ///     .await?;
    /// // SQL: SELECT DISTINCT * FROM users
    ///
    /// // 只查询 distinct 的特定列
    /// let categories = Novel::select()
    ///     .returning::<CategoryRow>()
    ///     .distinct()
    ///     .all(&pool)
    ///     .await?;
    /// // SQL: SELECT DISTINCT "category" FROM novels
    /// ```
    pub fn distinct(mut self) -> Self {
        self.distinct = DistinctMode::All;
        self
    }

    /// 使用 DISTINCT ON（PostgreSQL 特定语法）
    ///
    /// 根据指定的列去重，返回每组的第一行
    ///
    /// # Example
    /// ```ignore
    /// // 每个分类返回一个商品
    /// let products = Product::select()
    ///     .distinct_on(Product::COLUMNS.category)
    ///     .order_by(Product::COLUMNS.category)
    ///     .order_by(Product::COLUMNS.price.desc())
    ///     .all(&pool)
    ///     .await?;
    /// // SQL: SELECT DISTINCT ON ("category") * FROM products
    /// //      ORDER BY "category", "price" DESC
    /// ```
    pub fn distinct_on<F>(mut self, field: F) -> Self
    where
        F: Into<FieldInfo>,
    {
        self.distinct = DistinctMode::On(vec![field.into()]);
        self
    }

    /// 使用 DISTINCT ON 多个列（PostgreSQL 特定语法）
    ///
    /// # Example
    /// ```ignore
    /// let products = Product::select()
    ///     .distinct_on_many(vec![
    ///         Product::COLUMNS.category.into(),
    ///         Product::COLUMNS.brand.into(),
    ///     ])
    ///     .all(&pool)
    ///     .await?;
    /// // SQL: SELECT DISTINCT ON ("category", "brand") * FROM products
    /// ```
    pub fn distinct_on_many(mut self, fields: Vec<FieldInfo>) -> Self {
        self.distinct = DistinctMode::On(fields);
        self
    }

    /// Add a PostgreSQL row-level locking clause (`FOR UPDATE`, `FOR NO KEY UPDATE`,
    /// `FOR SHARE`, or `FOR KEY SHARE`) with an explicit wait policy (`Wait`, `NoWait`,
    /// or `SkipLocked`).
    ///
    /// By default, the generated clause targets the primary table (`FOR ... OF <table>`)
    /// so that joined tables in `INNER JOIN` or `LEFT JOIN` queries are not locked
    /// unintentionally (which could cause contention or make `SKIP LOCKED` skip otherwise
    /// claimable rows). Use [`Self::lock_of`] or [`Self::for_update_of`] to specify
    /// explicit `OF` target table(s) or alias(es).
    ///
    /// Should be executed inside a transaction so locks remain held until commit or rollback.
    ///
    /// # PostgreSQL restrictions
    ///
    /// Row-level locking cannot be combined with `DISTINCT`, `DISTINCT ON`, `GROUP BY`,
    /// aggregate queries (not expressible through `SelectBuilder`), or the nullable side
    /// of an outer join (`LEFT JOIN` right-hand table or `RIGHT JOIN` left-hand/primary
    /// tables). [`Self::try_build`], [`Self::one`], [`Self::all`], and [`Self::optional`]
    /// reject these invalid combinations with [`crate::Error::InvalidQuery`] before
    /// executing the query.
    pub fn lock(mut self, strength: RowLockStrength, wait: RowLockWait) -> Self {
        self.row_lock = Some(RowLock {
            strength,
            wait,
            of_tables: None,
        });
        self
    }

    /// Add a PostgreSQL row-level locking clause targeting explicit table(s) or alias(es)
    /// (`FOR <strength> OF "t1", "t2" [NOWAIT | SKIP LOCKED]`).
    ///
    /// Each entry is emitted as a **double-quoted (case-sensitive)** PostgreSQL identifier
    /// (`"` escaped as `""`). Pass the exact, unqualified relation name or alias **without**
    /// surrounding double quotes (for example, `"users"` for an unquoted `FROM users` table,
    /// or `"Jobs"` for a quoted `FROM "Jobs"` table). Validation compares these explicit
    /// targets case-sensitively against the normalized relation identifiers in `FROM` / `JOIN`
    /// clauses so validation matches the generated SQL.
    ///
    /// Passing an empty list, an empty name, or a name containing NUL bytes causes
    /// [`Self::try_build`] / query execution to return [`crate::Error::InvalidQuery`].
    /// Unchecked [`Self::build`] falls back to `OF <primary_table>` if the `OF` list is empty so
    /// row locking is never silently dropped.
    ///
    /// See [`Self::lock`] for PostgreSQL restrictions with `DISTINCT`, `GROUP BY`, and
    /// outer joins.
    ///
    /// # Example
    ///
    /// ```
    /// use conservator::{Domain, RowLockStrength, RowLockWait};
    ///
    /// #[derive(Debug, Domain)]
    /// #[domain(table = "jobs")]
    /// pub struct Job {
    ///     #[domain(primary_key)]
    ///     pub id: i32,
    /// }
    ///
    /// let sql = Job::select()
    ///     .lock_of(RowLockStrength::Update, RowLockWait::SkipLocked, ["jobs"])
    ///     .try_build()
    ///     .unwrap();
    /// assert!(sql.sql.ends_with("FOR UPDATE OF \"jobs\" SKIP LOCKED"));
    /// ```
    pub fn lock_of<I, S>(mut self, strength: RowLockStrength, wait: RowLockWait, tables: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.row_lock = Some(RowLock {
            strength,
            wait,
            of_tables: Some(tables.into_iter().map(Into::into).collect()),
        });
        self
    }

    /// Add `FOR UPDATE OF <tables>` row-level lock targeting explicit table(s) or alias(es).
    pub fn for_update_of<I, S>(self, tables: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.lock_of(RowLockStrength::Update, RowLockWait::Wait, tables)
    }

    /// Add `FOR UPDATE OF <table>` row-level lock (waits on conflicting locks).
    pub fn for_update(self) -> Self {
        self.lock(RowLockStrength::Update, RowLockWait::Wait)
    }

    /// Add `FOR UPDATE OF <table> SKIP LOCKED` row-level lock (ideal for job/task queues).
    pub fn for_update_skip_locked(self) -> Self {
        self.lock(RowLockStrength::Update, RowLockWait::SkipLocked)
    }

    /// Add `FOR UPDATE OF <table> NOWAIT` row-level lock (fails immediately if rows are locked).
    pub fn for_update_nowait(self) -> Self {
        self.lock(RowLockStrength::Update, RowLockWait::NoWait)
    }

    /// Add `FOR NO KEY UPDATE OF <table>` row-level lock.
    pub fn for_no_key_update(self) -> Self {
        self.lock(RowLockStrength::NoKeyUpdate, RowLockWait::Wait)
    }

    /// Add `FOR SHARE OF <table>` row-level lock.
    pub fn for_share(self) -> Self {
        self.lock(RowLockStrength::Share, RowLockWait::Wait)
    }

    /// Add `FOR KEY SHARE OF <table>` row-level lock.
    pub fn for_key_share(self) -> Self {
        self.lock(RowLockStrength::KeyShare, RowLockWait::Wait)
    }

    fn primary_relation_name(&self) -> Result<String, crate::Error> {
        match &self.table_alias {
            Some(alias) => {
                crate::conn::quote_pg_ident(alias)?;
                Ok(alias.clone())
            }
            None => Ok(normalize_relation_name(effective_relation_name(
                T::TABLE_NAME,
            ))),
        }
    }

    fn join_relation_name(join: &JoinClause) -> Result<String, crate::Error> {
        match &join.alias {
            Some(alias) => {
                crate::conn::quote_pg_ident(alias)?;
                Ok(alias.clone())
            }
            None => Ok(normalize_relation_name(effective_relation_name(join.table))),
        }
    }

    /// Resolve which relation each table's unaliased columns refer to (see
    /// [Column resolution](Self::join#column-resolution)).
    fn relation_scope(
        &self,
        quoted_primary_alias: Option<&str>,
    ) -> Result<RelationScope, crate::Error> {
        let mut scope = RelationScope::default();
        scope.entries.push(ScopeEntry {
            table: TableKey::parse(T::TABLE_NAME),
            alias: quoted_primary_alias.map(str::to_string),
        });
        // (entry index, JOIN table expression) for entries named by an inline alias
        let mut inline_entries = Vec::new();
        for join in &self.joins {
            let (table, inline_alias) = split_inline_alias(join.table);
            let alias = match (&join.alias, inline_alias) {
                (Some(_), Some(_)) => {
                    return Err(crate::Error::InvalidQuery(format!(
                        "JOIN table '{}' already contains an alias; pass the bare table name \
                         to join_as(...) / left_join_as(...) / right_join_as(...)",
                        join.table
                    )));
                }
                (Some(alias), None) => Some(crate::conn::quote_pg_ident(alias)?),
                (None, Some(inline_alias)) => {
                    inline_entries.push((scope.entries.len(), join.table));
                    Some(inline_alias.to_string())
                }
                (None, None) => None,
            };
            scope.entries.push(ScopeEntry {
                table: TableKey::parse(table),
                alias,
            });
        }

        for (index, table_expr) in inline_entries {
            let table = &scope.entries[index].table;
            let repeated = scope
                .entries
                .iter()
                .enumerate()
                .any(|(other, entry)| other != index && entry.table.may_match(table));
            if repeated {
                return Err(crate::Error::InvalidQuery(format!(
                    "inline alias in JOIN table '{}' is not allowed because table '{}' \
                     appears more than once in FROM/JOIN; use join_as(...) / \
                     left_join_as(...) / right_join_as(...) instead",
                    table_expr, table.name
                )));
            }
        }

        Ok(scope)
    }

    fn validate_joins_and_aliases(&self) -> Result<(), crate::Error> {
        let primary_rel = self.primary_relation_name()?;
        let mut seen_relations = HashSet::new();
        seen_relations.insert(primary_rel);

        for join in &self.joins {
            if join.table.trim().is_empty() {
                return Err(crate::Error::InvalidQuery(
                    "JOIN table name must not be empty".to_string(),
                ));
            }
            if join.table.contains('\0') {
                return Err(crate::Error::InvalidQuery(
                    "JOIN table name must not contain NUL bytes".to_string(),
                ));
            }
            let joined_rel = Self::join_relation_name(join)?;
            if !seen_relations.insert(joined_rel.clone()) {
                return Err(crate::Error::InvalidQuery(format!(
                    "duplicate table or alias '{}' in FROM/JOIN clause; \
                     use .alias(...) / .join_as(...) to assign distinct aliases",
                    joined_rel
                )));
            }
        }

        // Every `.aliased(...)` name must be a relation in FROM/JOIN. It is emitted quoted, so it
        // must match exactly (an inline alias such as `join("projects P")` is `p`).
        let mut fields: Vec<FieldInfo> = self.select_columns.iter().map(|col| col.field).collect();
        if let Some(expr) = &self.filter_expr {
            fields.extend(expr.fields());
        }
        for join in &self.joins {
            fields.extend(join.on.fields());
        }
        fields.extend(self.group_by.iter().copied());
        for order in &self.order_by {
            if let OrderByExpr::Field(ordered) = order {
                fields.push(ordered.field);
            }
        }
        if let DistinctMode::On(distinct_on) = &self.distinct {
            fields.extend(distinct_on.iter().copied());
        }
        for field in fields {
            if let Some(alias) = field
                .table_alias()
                .filter(|alias| !seen_relations.contains(*alias))
            {
                let mut relations: Vec<&str> = seen_relations.iter().map(String::as_str).collect();
                relations.sort_unstable();
                return Err(crate::Error::InvalidQuery(format!(
                    "column \"{}\" is qualified with alias '{}', which is not a table or alias \
                     in FROM/JOIN ({}); inline aliases are folded to lowercase like unquoted SQL \
                     identifiers",
                    field.name,
                    alias,
                    relations.join(", ")
                )));
            }
        }

        Ok(())
    }

    fn validate_select_columns(&self, check_returning_coverage: bool) -> Result<(), crate::Error> {
        if self.select_columns.is_empty() {
            return Ok(());
        }

        let mut output_names = HashSet::with_capacity(self.select_columns.len());
        for col in &self.select_columns {
            if let Some(table_alias) = col.field.table_alias() {
                crate::conn::quote_pg_ident(table_alias)?;
            }
            if let Some(alias) = &col.alias {
                crate::conn::quote_pg_ident(alias)?;
            }
            let out_name = col.output_name();
            if !output_names.insert(out_name) {
                return Err(crate::Error::InvalidQuery(format!(
                    "duplicate output column name '{}' in SELECT projection; \
                     use .select_column_as(...) to give each column a distinct alias",
                    out_name
                )));
            }
        }

        if check_returning_coverage {
            let missing: Vec<&str> = Returning::COLUMN_NAMES
                .iter()
                .copied()
                .filter(|col| !output_names.contains(col))
                .collect();
            if !missing.is_empty() {
                return Err(crate::Error::InvalidQuery(format!(
                    "SELECT projection is missing column(s) required by Returning: {}",
                    missing.join(", ")
                )));
            }
        }

        Ok(())
    }

    fn validate_row_lock(&self) -> Result<(), crate::Error> {
        let Some(row_lock) = &self.row_lock else {
            return Ok(());
        };

        if !matches!(self.distinct, DistinctMode::None) {
            return Err(crate::Error::InvalidQuery(
                "row-level locking cannot be combined with DISTINCT or DISTINCT ON".to_string(),
            ));
        }

        if !self.group_by.is_empty() {
            return Err(crate::Error::InvalidQuery(
                "row-level locking cannot be combined with GROUP BY".to_string(),
            ));
        }

        let primary_rel = self.primary_relation_name()?;
        let locked_targets: Vec<String> = match &row_lock.of_tables {
            None => vec![primary_rel.clone()],
            Some(tables) => {
                if tables.is_empty() {
                    return Err(crate::Error::InvalidQuery(
                        "row-level locking OF clause requires at least one table name".to_string(),
                    ));
                }
                let mut targets = Vec::with_capacity(tables.len());
                for table in tables {
                    crate::conn::quote_pg_ident(table)?;
                    // Explicit `OF` names are emitted as double-quoted PostgreSQL identifiers
                    // (case-sensitive), so compare using the exact string rather than folding
                    // to lowercase like an unquoted identifier.
                    targets.push(table.clone());
                }
                targets
            }
        };

        // Determine relations on the nullable side of LEFT / RIGHT outer joins
        let mut seen_relations = vec![primary_rel];
        let mut nullable_relations: Vec<String> = Vec::new();
        for join in &self.joins {
            let joined_rel = Self::join_relation_name(join)?;
            match join.join_type {
                JoinType::Inner => {}
                JoinType::Left => {
                    nullable_relations.push(joined_rel.clone());
                }
                JoinType::Right => {
                    nullable_relations.extend(seen_relations.iter().cloned());
                }
            }
            seen_relations.push(joined_rel);
        }

        for target in &locked_targets {
            if !seen_relations.iter().any(|r| r == target) {
                return Err(crate::Error::InvalidQuery(format!(
                    "row-level locking target '{}' is not a table or alias in FROM/JOIN \
                     (names are matched exactly; inline aliases are folded to lowercase)",
                    target
                )));
            }
            if nullable_relations.iter().any(|n| n == target) {
                return Err(crate::Error::InvalidQuery(format!(
                    "row-level locking cannot be applied to '{}' because it is on the nullable side of an outer join",
                    target
                )));
            }
        }

        Ok(())
    }

    fn resolve_limit_offset_checked(&self) -> Result<(Option<i64>, Option<i64>), crate::Error> {
        let limit = match self.limit {
            Some(v) => Some(i64::try_from(v).map_err(|_| {
                crate::Error::InvalidQuery(format!(
                    "LIMIT value {} exceeds PostgreSQL BIGINT maximum ({})",
                    v,
                    i64::MAX
                ))
            })?),
            None => None,
        };
        let offset = match self.offset {
            Some(v) => Some(i64::try_from(v).map_err(|_| {
                crate::Error::InvalidQuery(format!(
                    "OFFSET value {} exceeds PostgreSQL BIGINT maximum ({})",
                    v,
                    i64::MAX
                ))
            })?),
            None => None,
        };
        Ok((limit, offset))
    }

    fn format_from_clause(quoted_primary_alias: Option<&str>) -> String {
        match quoted_primary_alias {
            Some(alias) => format!("{} AS {}", T::TABLE_NAME, alias),
            None => T::TABLE_NAME.to_string(),
        }
    }

    fn format_select_columns_checked(
        select_columns: &[SelectColumn],
        use_qualified: bool,
        quoted_primary_alias: Option<&str>,
        scope: Option<&RelationScope>,
    ) -> Result<String, crate::Error> {
        if !select_columns.is_empty() {
            let mut cols = Vec::with_capacity(select_columns.len());
            for col in select_columns {
                cols.push(col.try_to_sql(use_qualified, scope)?);
            }
            return Ok(cols.join(", "));
        }
        if use_qualified {
            let prefix = quoted_primary_alias.unwrap_or(T::TABLE_NAME);
            Ok(Returning::COLUMN_NAMES
                .iter()
                .map(|name| format!("{}.\"{}\"", prefix, name))
                .collect::<Vec<_>>()
                .join(", "))
        } else {
            Ok(Returning::COLUMN_NAMES
                .iter()
                .map(|name| format!("\"{}\"", name))
                .collect::<Vec<_>>()
                .join(", "))
        }
    }

    fn format_select_columns_unchecked(
        select_columns: &[SelectColumn],
        use_qualified: bool,
        quoted_primary_alias: Option<&str>,
        scope: Option<&RelationScope>,
    ) -> String {
        if !select_columns.is_empty() {
            return select_columns
                .iter()
                .map(|col| col.to_sql_unchecked(use_qualified, scope))
                .collect::<Vec<_>>()
                .join(", ");
        }
        if use_qualified {
            let prefix = quoted_primary_alias.unwrap_or(T::TABLE_NAME);
            Returning::COLUMN_NAMES
                .iter()
                .map(|name| format!("{}.\"{}\"", prefix, name))
                .collect::<Vec<_>>()
                .join(", ")
        } else {
            Returning::COLUMN_NAMES
                .iter()
                .map(|name| format!("\"{}\"", name))
                .collect::<Vec<_>>()
                .join(", ")
        }
    }

    fn try_build_inner(
        self,
        quoted_primary_alias: Option<String>,
        relation_scope: &RelationScope,
        lock_sql: Option<String>,
        limit: Option<i64>,
        offset: Option<i64>,
    ) -> Result<SqlResult, crate::Error> {
        let mut sql_parts = Vec::new();
        let mut all_values: Vec<Value> = Vec::new();
        let mut param_idx = 1usize;
        let use_qualified = !self.joins.is_empty() || quoted_primary_alias.is_some();
        let scope = Some(relation_scope);

        let columns = Self::format_select_columns_checked(
            &self.select_columns,
            use_qualified,
            quoted_primary_alias.as_deref(),
            scope,
        )?;

        let distinct_clause = match &self.distinct {
            DistinctMode::None => String::new(),
            DistinctMode::All => "DISTINCT ".to_string(),
            DistinctMode::On(fields) => {
                let mut field_names = Vec::with_capacity(fields.len());
                for f in fields {
                    field_names.push(f.try_format_sql(use_qualified, scope)?);
                }
                format!("DISTINCT ON ({}) ", field_names.join(", "))
            }
        };

        let from_clause = Self::format_from_clause(quoted_primary_alias.as_deref());
        sql_parts.push(format!(
            "SELECT {}{} FROM {}",
            distinct_clause, columns, from_clause
        ));

        // JOIN 子句（ON 总是启用带表前缀的列引用）
        for join in self.joins {
            let (on_sql, on_values, next_idx) = join
                .on
                .try_build_internal_with_context(param_idx, true, scope)?;
            let target_table = match &join.alias {
                Some(alias) => format!("{} AS {}", join.table, crate::conn::quote_pg_ident(alias)?),
                None => join.table.to_string(),
            };
            sql_parts.push(format!(
                "{} {} ON {}",
                join.join_type.to_sql(),
                target_table,
                on_sql
            ));
            all_values.extend(on_values);
            param_idx = next_idx;
        }

        // WHERE 子句
        if let Some(expr) = self.filter_expr {
            let (where_sql, where_values, next_idx) =
                expr.try_build_internal_with_context(param_idx, use_qualified, scope)?;
            sql_parts.push(format!("WHERE {}", where_sql));
            all_values.extend(where_values);
            param_idx = next_idx;
        }

        // GROUP BY 子句
        if !self.group_by.is_empty() {
            let mut group_by_cols = Vec::with_capacity(self.group_by.len());
            for f in &self.group_by {
                group_by_cols.push(f.try_format_sql(use_qualified, scope)?);
            }
            sql_parts.push(format!("GROUP BY {}", group_by_cols.join(", ")));
        }

        // ORDER BY 子句
        if !self.order_by.is_empty() {
            let mut order_by_cols = Vec::with_capacity(self.order_by.len());
            for expr in &self.order_by {
                order_by_cols.push(expr.try_to_sql_with_qualifier(use_qualified, scope)?);
            }
            sql_parts.push(format!("ORDER BY {}", order_by_cols.join(", ")));
        }

        // LIMIT 子句（使用绑定参数，避免不同分页参数产生多条预编译语句）
        if let Some(limit) = limit {
            sql_parts.push(format!("LIMIT ${}", param_idx));
            all_values.push(Value::new(limit));
            param_idx += 1;
        }

        // OFFSET 子句（使用绑定参数，避免不同分页参数产生多条预编译语句）
        if let Some(offset) = offset {
            sql_parts.push(format!("OFFSET ${}", param_idx));
            all_values.push(Value::new(offset));
            param_idx += 1;
        }

        // Row-level locking clause (PostgreSQL places FOR ... after LIMIT/OFFSET)
        if let Some(lock_clause) = lock_sql {
            sql_parts.push(lock_clause);
        }

        let _ = param_idx; // 消除未使用警告

        Ok(SqlResult {
            sql: sql_parts.join(" "),
            values: all_values,
        })
    }

    fn build_inner(
        self,
        quoted_primary_alias: Option<String>,
        relation_scope: &RelationScope,
        lock_sql: Option<String>,
        limit: Option<i64>,
        offset: Option<i64>,
    ) -> SqlResult {
        let mut sql_parts = Vec::new();
        let mut all_values: Vec<Value> = Vec::new();
        let mut param_idx = 1usize;
        let use_qualified = !self.joins.is_empty() || quoted_primary_alias.is_some();
        let scope = Some(relation_scope);

        let columns = Self::format_select_columns_unchecked(
            &self.select_columns,
            use_qualified,
            quoted_primary_alias.as_deref(),
            scope,
        );

        let distinct_clause = match &self.distinct {
            DistinctMode::None => String::new(),
            DistinctMode::All => "DISTINCT ".to_string(),
            DistinctMode::On(fields) => {
                let field_names = fields
                    .iter()
                    .map(|f| f.format_sql_unchecked(use_qualified, scope))
                    .collect::<Vec<_>>()
                    .join(", ");
                format!("DISTINCT ON ({}) ", field_names)
            }
        };

        let from_clause = Self::format_from_clause(quoted_primary_alias.as_deref());
        sql_parts.push(format!(
            "SELECT {}{} FROM {}",
            distinct_clause, columns, from_clause
        ));

        // JOIN 子句（ON 总是启用带表前缀的列引用）
        for join in self.joins {
            let (on_sql, on_values, next_idx) =
                join.on.build_internal_with_context(param_idx, true, scope);
            let target_table = match &join.alias {
                Some(alias) => {
                    let quoted = crate::conn::quote_pg_ident(alias).unwrap_or_else(|err| {
                        panic!(
                            "invalid JOIN alias in SelectBuilder::build(): {err}; \
                             use try_build() to handle errors without panicking"
                        )
                    });
                    format!("{} AS {}", join.table, quoted)
                }
                None => join.table.to_string(),
            };
            sql_parts.push(format!(
                "{} {} ON {}",
                join.join_type.to_sql(),
                target_table,
                on_sql
            ));
            all_values.extend(on_values);
            param_idx = next_idx;
        }

        // WHERE 子句
        if let Some(expr) = self.filter_expr {
            let (where_sql, where_values, next_idx) =
                expr.build_internal_with_context(param_idx, use_qualified, scope);
            sql_parts.push(format!("WHERE {}", where_sql));
            all_values.extend(where_values);
            param_idx = next_idx;
        }

        // GROUP BY 子句
        if !self.group_by.is_empty() {
            let group_by_cols = self
                .group_by
                .iter()
                .map(|f| f.format_sql_unchecked(use_qualified, scope))
                .collect::<Vec<_>>()
                .join(", ");
            sql_parts.push(format!("GROUP BY {}", group_by_cols));
        }

        // ORDER BY 子句
        if !self.order_by.is_empty() {
            let order_by_cols = self
                .order_by
                .iter()
                .map(|expr| expr.to_sql_with_qualifier(use_qualified, scope))
                .collect::<Vec<_>>()
                .join(", ");
            sql_parts.push(format!("ORDER BY {}", order_by_cols));
        }

        // LIMIT 子句（使用绑定参数，避免不同分页参数产生多条预编译语句）
        if let Some(limit) = limit {
            sql_parts.push(format!("LIMIT ${}", param_idx));
            all_values.push(Value::new(limit));
            param_idx += 1;
        }

        // OFFSET 子句（使用绑定参数，避免不同分页参数产生多条预编译语句）
        if let Some(offset) = offset {
            sql_parts.push(format!("OFFSET ${}", param_idx));
            all_values.push(Value::new(offset));
            param_idx += 1;
        }

        // Row-level locking clause (PostgreSQL places FOR ... after LIMIT/OFFSET)
        if let Some(lock_clause) = lock_sql {
            sql_parts.push(lock_clause);
        }

        let _ = param_idx; // 消除未使用警告

        SqlResult {
            sql: sql_parts.join(" "),
            values: all_values,
        }
    }

    fn try_build_count(self) -> Result<SqlResult, crate::Error> {
        self.validate_joins_and_aliases()?;
        self.validate_select_columns(false)?;
        let quoted_primary_alias = match &self.table_alias {
            Some(alias) => Some(crate::conn::quote_pg_ident(alias)?),
            None => None,
        };
        let use_qualified = !self.joins.is_empty() || quoted_primary_alias.is_some();
        let relation_scope = self.relation_scope(quoted_primary_alias.as_deref())?;
        let scope = Some(&relation_scope);

        let mut all_values: Vec<Value> = Vec::new();
        let mut param_idx = 1usize;
        let needs_subquery =
            !matches!(self.distinct, DistinctMode::None) || !self.group_by.is_empty();

        let mut clause_parts = Vec::new();
        for join in self.joins {
            let (on_sql, on_values, next_idx) = join
                .on
                .try_build_internal_with_context(param_idx, true, scope)?;
            let target_table = match &join.alias {
                Some(alias) => format!("{} AS {}", join.table, crate::conn::quote_pg_ident(alias)?),
                None => join.table.to_string(),
            };
            clause_parts.push(format!(
                "{} {} ON {}",
                join.join_type.to_sql(),
                target_table,
                on_sql
            ));
            all_values.extend(on_values);
            param_idx = next_idx;
        }

        if let Some(expr) = self.filter_expr {
            let (where_sql, where_values, next_idx) =
                expr.try_build_internal_with_context(param_idx, use_qualified, scope)?;
            clause_parts.push(format!("WHERE {}", where_sql));
            all_values.extend(where_values);
            param_idx = next_idx;
        }

        if !self.group_by.is_empty() {
            let mut group_by_cols = Vec::with_capacity(self.group_by.len());
            for f in &self.group_by {
                group_by_cols.push(f.try_format_sql(use_qualified, scope)?);
            }
            clause_parts.push(format!("GROUP BY {}", group_by_cols.join(", ")));
        }

        let _ = param_idx;

        let tail = if clause_parts.is_empty() {
            String::new()
        } else {
            format!(" {}", clause_parts.join(" "))
        };

        let from_clause = Self::format_from_clause(quoted_primary_alias.as_deref());
        let sql = if needs_subquery {
            let columns = Self::format_select_columns_checked(
                &self.select_columns,
                use_qualified,
                quoted_primary_alias.as_deref(),
                scope,
            )?;
            let distinct_clause = match &self.distinct {
                DistinctMode::None => String::new(),
                DistinctMode::All => "DISTINCT ".to_string(),
                DistinctMode::On(fields) => {
                    let mut field_names = Vec::with_capacity(fields.len());
                    for f in fields {
                        field_names.push(f.try_format_sql(use_qualified, scope)?);
                    }
                    format!("DISTINCT ON ({}) ", field_names.join(", "))
                }
            };
            format!(
                "SELECT COUNT(*) FROM (SELECT {}{} FROM {}{}) AS \"_conservator_count\"",
                distinct_clause, columns, from_clause, tail
            )
        } else {
            format!("SELECT COUNT(*) FROM {}{}", from_clause, tail)
        };

        Ok(SqlResult {
            sql,
            values: all_values,
        })
    }

    fn try_build_exists(self) -> Result<SqlResult, crate::Error> {
        self.validate_joins_and_aliases()?;
        let quoted_primary_alias = match &self.table_alias {
            Some(alias) => Some(crate::conn::quote_pg_ident(alias)?),
            None => None,
        };
        let use_qualified = !self.joins.is_empty() || quoted_primary_alias.is_some();
        let relation_scope = self.relation_scope(quoted_primary_alias.as_deref())?;
        let scope = Some(&relation_scope);

        let mut all_values: Vec<Value> = Vec::new();
        let mut param_idx = 1usize;
        let mut clause_parts = Vec::new();

        for join in self.joins {
            let (on_sql, on_values, next_idx) = join
                .on
                .try_build_internal_with_context(param_idx, true, scope)?;
            let target_table = match &join.alias {
                Some(alias) => format!("{} AS {}", join.table, crate::conn::quote_pg_ident(alias)?),
                None => join.table.to_string(),
            };
            clause_parts.push(format!(
                "{} {} ON {}",
                join.join_type.to_sql(),
                target_table,
                on_sql
            ));
            all_values.extend(on_values);
            param_idx = next_idx;
        }

        if let Some(expr) = self.filter_expr {
            let (where_sql, where_values, next_idx) =
                expr.try_build_internal_with_context(param_idx, use_qualified, scope)?;
            clause_parts.push(format!("WHERE {}", where_sql));
            all_values.extend(where_values);
            param_idx = next_idx;
        }

        if !self.group_by.is_empty() {
            let mut group_by_cols = Vec::with_capacity(self.group_by.len());
            for f in &self.group_by {
                group_by_cols.push(f.try_format_sql(use_qualified, scope)?);
            }
            clause_parts.push(format!("GROUP BY {}", group_by_cols.join(", ")));
        }

        let _ = param_idx;

        let tail = if clause_parts.is_empty() {
            String::new()
        } else {
            format!(" {}", clause_parts.join(" "))
        };

        let from_clause = Self::format_from_clause(quoted_primary_alias.as_deref());
        Ok(SqlResult {
            sql: format!("SELECT EXISTS (SELECT 1 FROM {}{})", from_clause, tail),
            values: all_values,
        })
    }

    /// Validate and build the complete SQL query.
    ///
    /// Returns [`crate::Error::InvalidQuery`] if an invalid combination is detected
    /// (for example, row-level locking combined with `DISTINCT`, `GROUP BY`, or the
    /// nullable side of an outer join, an invalid `OF` target table list, duplicate or
    /// invalid table/column aliases, an unaliased column whose table appears more than once in
    /// `FROM` / `JOIN` (see [Column resolution](Self::join#column-resolution)), an explicit
    /// `SELECT` projection missing a column required by `Returning`, an invalid
    /// [`Expression::raw`] placeholder count, or a `LIMIT`/`OFFSET` exceeding PostgreSQL
    /// `BIGINT` range).
    ///
    /// [`Self::one`], [`Self::all`], and [`Self::optional`] call this method automatically.
    pub fn try_build(self) -> Result<SqlResult, crate::Error> {
        self.validate_joins_and_aliases()?;
        self.validate_select_columns(true)?;
        self.validate_row_lock()?;
        let quoted_primary_alias = match &self.table_alias {
            Some(alias) => Some(crate::conn::quote_pg_ident(alias)?),
            None => None,
        };
        let default_of_target = quoted_primary_alias
            .as_deref()
            .unwrap_or_else(|| effective_relation_name(T::TABLE_NAME));
        let (limit, offset) = self.resolve_limit_offset_checked()?;
        let lock_sql = match &self.row_lock {
            Some(row_lock) => Some(row_lock.to_sql(default_of_target)?),
            None => None,
        };
        let relation_scope = self.relation_scope(quoted_primary_alias.as_deref())?;
        self.try_build_inner(
            quoted_primary_alias,
            &relation_scope,
            lock_sql,
            limit,
            offset,
        )
    }

    /// 构建完整的 SQL 查询
    ///
    /// 返回包含 SQL 字符串和参数值的 SqlResult。
    /// 如需在构建阶段校验行锁与 `DISTINCT` / `GROUP BY` / 外连接的组合限制、表别名唯一性、
    /// 或显式投影列完整性，请使用 [`Self::try_build`]。
    ///
    /// Note: `build()` does not return `Result`; if an empty `lock_of([])` / `for_update_of([])`
    /// list was supplied, `build()` falls back to `OF <primary_table>` so row locking is never
    /// silently dropped (whereas [`Self::try_build`], [`Self::one`], [`Self::all`], and
    /// [`Self::optional`] return [`crate::Error::InvalidQuery`]).
    ///
    /// # Panics
    ///
    /// Panics if any [`Expression::raw`] filter/join predicate, column comparison operator, or
    /// table/column alias is invalid (for example empty or NUL-containing alias, placeholder
    /// mismatch, comments, or unbalanced parentheses), or if an unaliased column is ambiguous
    /// (see [Column resolution](Self::join#column-resolution)). Use [`Self::try_build`] to
    /// receive [`crate::Error::InvalidQuery`] instead of panicking.
    pub fn build(self) -> SqlResult {
        let quoted_primary_alias = self.table_alias.as_deref().map(|alias| {
            crate::conn::quote_pg_ident(alias).unwrap_or_else(|err| {
                panic!(
                    "invalid table alias in SelectBuilder::build(): {err}; \
                     use try_build() to handle errors without panicking"
                )
            })
        });
        let default_of_target = quoted_primary_alias
            .as_deref()
            .unwrap_or_else(|| effective_relation_name(T::TABLE_NAME));
        let limit = self.limit.map(|v| i64::try_from(v).unwrap_or(i64::MAX));
        let offset = self.offset.map(|v| i64::try_from(v).unwrap_or(i64::MAX));
        let lock_sql = self
            .row_lock
            .as_ref()
            .map(|row_lock| row_lock.to_sql_unchecked(default_of_target));
        let relation_scope = self
            .relation_scope(quoted_primary_alias.as_deref())
            .unwrap_or_else(|err| {
                panic!(
                    "invalid JOIN in SelectBuilder::build(): {err}; \
                     use try_build() to handle errors without panicking"
                )
            });
        self.build_inner(
            quoted_primary_alias,
            &relation_scope,
            lock_sql,
            limit,
            offset,
        )
    }

    /// 执行查询并返回单个结果
    pub async fn one<E: Executor>(self, executor: &E) -> Result<Returning, crate::Error>
    where
        Returning: Selectable,
    {
        let sql_result = self.try_build()?;
        let prepared = super::PreparedParams::new(sql_result.values)?;
        let param_refs = prepared.as_params();

        // 执行查询
        let row = executor.query_one(&sql_result.sql, &param_refs).await?;

        // 调用 Selectable 的 from_row 方法
        Returning::from_row(&row)
    }

    /// 执行查询并返回所有结果
    pub async fn all<E: Executor>(self, executor: &E) -> Result<Vec<Returning>, crate::Error>
    where
        Returning: Selectable,
    {
        let sql_result = self.try_build()?;
        let prepared = super::PreparedParams::new(sql_result.values)?;
        let param_refs = prepared.as_params();

        // 执行查询
        let rows = executor.query(&sql_result.sql, &param_refs).await?;

        // 转换每一行
        let mut results = Vec::with_capacity(rows.len());
        for row in rows {
            results.push(Returning::from_row(&row)?);
        }
        Ok(results)
    }

    /// 执行查询并返回可选结果
    pub async fn optional<E: Executor>(
        self,
        executor: &E,
    ) -> Result<Option<Returning>, crate::Error>
    where
        Returning: Selectable,
    {
        let sql_result = self.try_build()?;
        let prepared = super::PreparedParams::new(sql_result.values)?;
        let param_refs = prepared.as_params();

        // 执行查询（使用 query，如果没有行则返回 None）
        let rows = executor.query_opt(&sql_result.sql, &param_refs).await?;
        match rows {
            Some(row) => Ok(Some(Returning::from_row(&row)?)),
            None => Ok(None),
        }
    }

    /// Execute a `COUNT(*)` query returning the number of matching rows (or distinct/grouped
    /// result rows when `DISTINCT` / `DISTINCT ON` / `GROUP BY` is set).
    ///
    /// Ignores `ORDER BY`, `LIMIT`, `OFFSET`, and row-locking clauses so a filtered query
    /// builder can be counted directly.
    pub async fn count<E: Executor>(self, executor: &E) -> Result<i64, crate::Error> {
        let sql_result = self.try_build_count()?;
        let prepared = super::PreparedParams::new(sql_result.values)?;
        let param_refs = prepared.as_params();

        executor
            .query_scalar::<i64>(&sql_result.sql, &param_refs)
            .await
    }

    /// Execute a short-circuiting `SELECT EXISTS (SELECT 1 ...)` query returning `true`
    /// if at least one row matches the current filters.
    ///
    /// Ignores `ORDER BY`, `LIMIT`, `OFFSET`, and row-locking clauses. To check whether a
    /// "next page" exists, do **not** call `.offset(n).exists(&pool)` (which ignores `OFFSET`);
    /// instead fetch `page_size + 1` rows (`.limit(page_size + 1).all(&pool)`) or probe with
    /// `.limit(1).offset(n).all(&pool)` and check `!rows.is_empty()`.
    pub async fn exists<E: Executor>(self, executor: &E) -> Result<bool, crate::Error> {
        let sql_result = self.try_build_exists()?;
        let prepared = super::PreparedParams::new(sql_result.values)?;
        let param_refs = prepared.as_params();

        executor
            .query_scalar::<bool>(&sql_result.sql, &param_refs)
            .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Value;
    use crate::expression::{Expression, Operator};

    // 模拟一个 Domain 实现用于测试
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

        fn from_row(row: &crate::Row) -> Result<Self, crate::Error> {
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

        async fn save<E: crate::Executor>(&self, _executor: &E) -> Result<(), crate::Error> {
            unimplemented!()
        }
    }

    fn id_field() -> FieldInfo {
        FieldInfo::new("id", "users", true)
    }

    fn name_field() -> FieldInfo {
        FieldInfo::new("name", "users", false)
    }

    #[test]
    fn test_simple_select() {
        let result = SelectBuilder::<TestUser>::new().build();
        assert_eq!(result.sql, "SELECT \"id\", \"name\", \"email\" FROM users");
        assert!(result.values.is_empty());
    }

    #[test]
    fn test_select_with_filter() {
        let expr = Expression::comparison(id_field(), Operator::Eq, Value::new(1));
        let result = SelectBuilder::<TestUser>::new().filter(expr).build();
        assert_eq!(
            result.sql,
            "SELECT \"id\", \"name\", \"email\" FROM users WHERE \"id\" = $1"
        );
        assert_eq!(result.values.len(), 1);
    }

    #[test]
    fn test_select_with_order_by() {
        let result = SelectBuilder::<TestUser>::new()
            .order_by(id_field()) // 默认升序
            .build();
        assert_eq!(
            result.sql,
            "SELECT \"id\", \"name\", \"email\" FROM users ORDER BY \"id\" ASC"
        );
    }

    #[test]
    fn test_select_with_limit_offset() {
        let result = SelectBuilder::<TestUser>::new()
            .limit(10)
            .offset(20)
            .build();
        assert_eq!(
            result.sql,
            "SELECT \"id\", \"name\", \"email\" FROM users LIMIT $1 OFFSET $2"
        );
        assert_eq!(result.values.len(), 2);

        // Different LIMIT/OFFSET values must produce the exact same SQL text for statement caching
        let page2 = SelectBuilder::<TestUser>::new()
            .limit(10)
            .offset(40)
            .build();
        assert_eq!(page2.sql, result.sql);
        assert_eq!(page2.values.len(), 2);
    }

    #[test]
    fn test_select_with_group_by() {
        let result = SelectBuilder::<TestUser>::new()
            .group_by(name_field())
            .build();
        assert_eq!(
            result.sql,
            "SELECT \"id\", \"name\", \"email\" FROM users GROUP BY \"name\""
        );
    }

    #[test]
    fn test_complex_select() {
        use crate::builder::{Order, OrderedField};

        let expr = Expression::comparison(id_field(), Operator::Gt, Value::new(10));
        let result = SelectBuilder::<TestUser>::new()
            .filter(expr)
            .order_by(OrderedField::new(name_field(), Order::Desc))
            .limit(50)
            .offset(100)
            .build();
        assert_eq!(
            result.sql,
            "SELECT \"id\", \"name\", \"email\" FROM users WHERE \"id\" > $1 ORDER BY \"name\" DESC LIMIT $2 OFFSET $3"
        );
        assert_eq!(result.values.len(), 3);
    }

    #[test]
    fn test_select_with_distinct() {
        let result = SelectBuilder::<TestUser>::new().distinct().build();
        assert_eq!(
            result.sql,
            "SELECT DISTINCT \"id\", \"name\", \"email\" FROM users"
        );
        assert!(result.values.is_empty());
    }

    #[test]
    fn test_select_distinct_with_filter() {
        let expr = Expression::comparison(id_field(), Operator::Gt, Value::new(10));
        let result = SelectBuilder::<TestUser>::new()
            .distinct()
            .filter(expr)
            .build();
        assert_eq!(
            result.sql,
            "SELECT DISTINCT \"id\", \"name\", \"email\" FROM users WHERE \"id\" > $1"
        );
        assert_eq!(result.values.len(), 1);
    }

    #[test]
    fn test_select_with_random_order() {
        use crate::builder::random;

        let result = SelectBuilder::<TestUser>::new()
            .order_by(random())
            .limit(10)
            .build();
        assert_eq!(
            result.sql,
            "SELECT \"id\", \"name\", \"email\" FROM users ORDER BY random() LIMIT $1"
        );
        assert_eq!(result.values.len(), 1);
    }

    #[test]
    fn test_select_with_mixed_ordering() {
        use crate::builder::{Order, OrderedField, random};

        let result = SelectBuilder::<TestUser>::new()
            .order_by(OrderedField::new(name_field(), Order::Asc))
            .order_by(random())
            .build();
        assert_eq!(
            result.sql,
            "SELECT \"id\", \"name\", \"email\" FROM users ORDER BY \"name\" ASC, random()"
        );
        assert!(result.values.is_empty());
    }

    #[test]
    fn test_select_with_distinct_on() {
        let result = SelectBuilder::<TestUser>::new()
            .distinct_on(name_field())
            .order_by(name_field())
            .build();
        assert_eq!(
            result.sql,
            "SELECT DISTINCT ON (\"name\") \"id\", \"name\", \"email\" FROM users ORDER BY \"name\" ASC"
        );
        assert!(result.values.is_empty());
    }

    #[test]
    fn test_select_with_distinct_on_many() {
        let result = SelectBuilder::<TestUser>::new()
            .distinct_on_many(vec![name_field(), id_field()])
            .order_by(name_field())
            .order_by(id_field())
            .build();
        assert_eq!(
            result.sql,
            "SELECT DISTINCT ON (\"name\", \"id\") \"id\", \"name\", \"email\" FROM users ORDER BY \"name\" ASC, \"id\" ASC"
        );
        assert!(result.values.is_empty());
    }

    #[test]
    fn test_select_with_row_lock_strengths_and_wait_policies() {
        let base = "SELECT \"id\", \"name\", \"email\" FROM users";

        assert_eq!(
            SelectBuilder::<TestUser>::new().for_update().build().sql,
            format!("{} FOR UPDATE OF users", base)
        );
        assert_eq!(
            SelectBuilder::<TestUser>::new()
                .for_update_skip_locked()
                .build()
                .sql,
            format!("{} FOR UPDATE OF users SKIP LOCKED", base)
        );
        assert_eq!(
            SelectBuilder::<TestUser>::new()
                .for_update_nowait()
                .build()
                .sql,
            format!("{} FOR UPDATE OF users NOWAIT", base)
        );
        assert_eq!(
            SelectBuilder::<TestUser>::new()
                .for_no_key_update()
                .build()
                .sql,
            format!("{} FOR NO KEY UPDATE OF users", base)
        );
        assert_eq!(
            SelectBuilder::<TestUser>::new().for_share().build().sql,
            format!("{} FOR SHARE OF users", base)
        );
        assert_eq!(
            SelectBuilder::<TestUser>::new().for_key_share().build().sql,
            format!("{} FOR KEY SHARE OF users", base)
        );
        assert_eq!(
            SelectBuilder::<TestUser>::new()
                .lock(RowLockStrength::NoKeyUpdate, RowLockWait::SkipLocked)
                .build()
                .sql,
            format!("{} FOR NO KEY UPDATE OF users SKIP LOCKED", base)
        );
        assert_eq!(
            SelectBuilder::<TestUser>::new()
                .lock(RowLockStrength::Share, RowLockWait::NoWait)
                .build()
                .sql,
            format!("{} FOR SHARE OF users NOWAIT", base)
        );
        assert_eq!(
            SelectBuilder::<TestUser>::new()
                .lock(RowLockStrength::KeyShare, RowLockWait::SkipLocked)
                .build()
                .sql,
            format!("{} FOR KEY SHARE OF users SKIP LOCKED", base)
        );
    }

    #[test]
    fn test_select_row_lock_of_and_join_default_targets_primary_table() {
        let on = Expression::comparison(
            FieldInfo::new("project_id", "projects", true),
            Operator::Eq,
            Value::new(1),
        );
        let joined = SelectBuilder::<TestUser>::new()
            .join("projects", on)
            .for_update_skip_locked()
            .try_build()
            .unwrap();
        assert_eq!(
            joined.sql,
            "SELECT users.\"id\", users.\"name\", users.\"email\" FROM users INNER JOIN projects ON projects.\"project_id\" = $1 FOR UPDATE OF users SKIP LOCKED"
        );

        let on2 = Expression::comparison(
            FieldInfo::new("project_id", "projects", true).aliased("p"),
            Operator::Eq,
            Value::new(1),
        );
        let explicit = SelectBuilder::<TestUser>::new()
            .join("projects p", on2)
            .lock_of(RowLockStrength::Update, RowLockWait::NoWait, ["users", "p"])
            .try_build()
            .unwrap();
        assert_eq!(
            explicit.sql,
            "SELECT users.\"id\", users.\"name\", users.\"email\" FROM users INNER JOIN projects p ON \"p\".\"project_id\" = $1 FOR UPDATE OF \"users\", \"p\" NOWAIT"
        );

        let for_update_of = SelectBuilder::<TestUser>::new()
            .for_update_of(["users"])
            .try_build()
            .unwrap();
        assert_eq!(
            for_update_of.sql,
            "SELECT \"id\", \"name\", \"email\" FROM users FOR UPDATE OF \"users\""
        );

        // Table name quoting prevents injection via explicit lock_of (unchecked build(); the
        // checked path rejects the name because it is not a relation in FROM)
        let injected =
            || SelectBuilder::<TestUser>::new().for_update_of(["users\"; DROP TABLE users; --"]);
        assert!(matches!(
            injected().try_build(),
            Err(crate::Error::InvalidQuery(_))
        ));
        let quoted_of = injected().build();
        assert_eq!(
            quoted_of.sql,
            "SELECT \"id\", \"name\", \"email\" FROM users FOR UPDATE OF \"users\"\"; DROP TABLE users; --\""
        );

        // Schema-qualified and aliased relation name extraction
        assert_eq!(effective_relation_name("public.jobs"), "jobs");
        assert_eq!(effective_relation_name("public.jobs AS j"), "j");
        assert_eq!(effective_relation_name("projects p"), "p");
    }

    #[test]
    fn test_select_row_lock_validation_rejects_invalid_combinations() {
        // DISTINCT + lock
        let err = SelectBuilder::<TestUser>::new()
            .distinct()
            .for_update()
            .try_build()
            .unwrap_err();
        assert!(matches!(err, crate::Error::InvalidQuery(_)));

        // DISTINCT ON + lock
        let err = SelectBuilder::<TestUser>::new()
            .distinct_on(name_field())
            .for_share()
            .try_build()
            .unwrap_err();
        assert!(matches!(err, crate::Error::InvalidQuery(_)));

        // GROUP BY + lock
        let err = SelectBuilder::<TestUser>::new()
            .group_by(name_field())
            .for_key_share()
            .try_build()
            .unwrap_err();
        assert!(matches!(err, crate::Error::InvalidQuery(_)));

        // RIGHT JOIN makes primary table nullable
        let on_right = Expression::comparison(id_field(), Operator::Eq, Value::new(1));
        let err = SelectBuilder::<TestUser>::new()
            .right_join("projects", on_right)
            .for_update()
            .try_build()
            .unwrap_err();
        assert!(matches!(err, crate::Error::InvalidQuery(_)));

        // RIGHT JOIN locking the non-nullable right-hand table is allowed
        let on_right_ok = Expression::comparison(id_field(), Operator::Eq, Value::new(1));
        assert!(
            SelectBuilder::<TestUser>::new()
                .right_join("projects", on_right_ok)
                .for_update_of(["projects"])
                .try_build()
                .is_ok()
        );

        // LEFT JOIN locking the primary (non-nullable) table is allowed
        let on_left_ok = Expression::comparison(id_field(), Operator::Eq, Value::new(1));
        assert!(
            SelectBuilder::<TestUser>::new()
                .left_join("projects p", on_left_ok)
                .for_update()
                .try_build()
                .is_ok()
        );

        // LEFT JOIN locking the nullable right-hand alias is rejected
        let on_left_bad = Expression::comparison(id_field(), Operator::Eq, Value::new(1));
        let err = SelectBuilder::<TestUser>::new()
            .left_join("projects p", on_left_bad)
            .for_update_of(["p"])
            .try_build()
            .unwrap_err();
        assert!(matches!(err, crate::Error::InvalidQuery(_)));

        // Empty OF table list or empty / NUL table name is rejected
        assert!(matches!(
            SelectBuilder::<TestUser>::new()
                .for_update_of(std::iter::empty::<&str>())
                .try_build(),
            Err(crate::Error::InvalidQuery(_))
        ));
        assert!(matches!(
            SelectBuilder::<TestUser>::new()
                .for_update_of([""])
                .try_build(),
            Err(crate::Error::InvalidQuery(_))
        ));
        assert!(matches!(
            SelectBuilder::<TestUser>::new()
                .for_update_of(["bad\0name"])
                .try_build(),
            Err(crate::Error::InvalidQuery(_))
        ));
    }

    #[test]
    fn test_select_row_lock_clause_order_and_returning_preservation() {
        struct UserIdOnly {
            #[allow(dead_code)]
            id: i32,
        }

        impl Selectable for UserIdOnly {
            const COLUMN_NAMES: &'static [&'static str] = &["id"];
            fn from_row(row: &crate::Row) -> Result<Self, crate::Error> {
                Ok(Self {
                    id: row.try_get("id")?,
                })
            }
        }

        let expr = Expression::comparison(id_field(), Operator::Gt, Value::new(5));
        let result = SelectBuilder::<TestUser>::new()
            .filter(expr)
            .order_by(id_field())
            .limit(10)
            .offset(5)
            .for_update_skip_locked()
            .returning::<UserIdOnly>()
            .try_build()
            .unwrap();
        assert_eq!(
            result.sql,
            "SELECT \"id\" FROM users WHERE \"id\" > $1 ORDER BY \"id\" ASC LIMIT $2 OFFSET $3 FOR UPDATE OF users SKIP LOCKED"
        );
        assert_eq!(result.values.len(), 3);
    }

    #[test]
    fn test_effective_relation_name_handles_quoted_spaces_dots_and_aliases() {
        assert_eq!(effective_relation_name("jobs"), "jobs");
        assert_eq!(effective_relation_name("public.jobs"), "jobs");
        assert_eq!(effective_relation_name("jobs j"), "j");
        assert_eq!(effective_relation_name("public.jobs AS j"), "j");
        assert_eq!(effective_relation_name("\"my table\""), "\"my table\"");
        assert_eq!(effective_relation_name("\"my.table\""), "\"my.table\"");
        assert_eq!(
            effective_relation_name("public.\"my.table\""),
            "\"my.table\""
        );
        assert_eq!(
            effective_relation_name("\"my schema\".\"my.table\""),
            "\"my.table\""
        );
        assert_eq!(
            effective_relation_name("\"my schema\".\"my table\" AS \"my alias\""),
            "\"my alias\""
        );
        assert_eq!(
            effective_relation_name("\"weird \"\"quoted\"\" name\""),
            "\"weird \"\"quoted\"\" name\""
        );
    }

    #[test]
    fn test_lock_of_case_sensitivity_and_build_empty_of_behavior() {
        // Explicit `lock_of` is case-sensitive (emitted as quoted identifier):
        // LEFT JOIN "Projects" makes "Projects" nullable, NOT "projects".
        let join_on = || Expression::comparison(id_field(), Operator::Eq, Value::new(1));
        let err_exact_case = SelectBuilder::<TestUser>::new()
            .left_join("\"Projects\"", join_on())
            .for_update_of(["Projects"])
            .try_build()
            .unwrap_err();
        assert!(matches!(err_exact_case, crate::Error::InvalidQuery(_)));

        // Quoted table with dots on nullable side of LEFT JOIN is also caught
        let err_dotted = SelectBuilder::<TestUser>::new()
            .left_join("\"my schema\".\"my.projects\"", join_on())
            .for_update_of(["my.projects"])
            .try_build()
            .unwrap_err();
        assert!(matches!(err_dotted, crate::Error::InvalidQuery(_)));

        // Quoted primary table "Jobs" vs unquoted LEFT JOIN jobs: explicit "Jobs" is NOT
        // folded to "jobs" so it is not falsely rejected as nullable.
        struct QuotedJobs;
        impl Selectable for QuotedJobs {
            const COLUMN_NAMES: &'static [&'static str] = &["id"];
            fn from_row(_row: &crate::Row) -> Result<Self, crate::Error> {
                Ok(Self)
            }
        }
        #[async_trait::async_trait]
        impl Domain for QuotedJobs {
            const PK_FIELD_NAME: &'static str = "id";
            const TABLE_NAME: &'static str = "\"Jobs\"";
            type PrimaryKey = i32;
            async fn save<E: Executor>(&self, _executor: &E) -> Result<(), crate::Error> {
                Ok(())
            }
        }

        let ok_distinct_case = SelectBuilder::<QuotedJobs>::new()
            .left_join("jobs", join_on())
            .for_update_of(["Jobs"])
            .try_build()
            .unwrap();
        assert!(ok_distinct_case.sql.ends_with("FOR UPDATE OF \"Jobs\""));

        // Unchecked build() with empty lock_of([]) falls back to OF <primary_table> so row
        // locking is never silently dropped, while try_build() returns Error::InvalidQuery.
        let built_empty = SelectBuilder::<TestUser>::new()
            .for_update_of(Vec::<&str>::new())
            .build();
        assert!(
            built_empty.sql.ends_with("FOR UPDATE OF users"),
            "unchecked build() must fall back to locking primary table, got: {}",
            built_empty.sql
        );

        let err_empty = SelectBuilder::<TestUser>::new()
            .for_update_of(Vec::<&str>::new())
            .try_build()
            .unwrap_err();
        assert!(matches!(err_empty, crate::Error::InvalidQuery(_)));
    }

    #[test]
    fn test_select_count_and_exists_sql_and_raw_validation() {
        let count_plain = SelectBuilder::<TestUser>::new()
            .filter(Expression::comparison(
                id_field(),
                Operator::Gt,
                Value::new(10),
            ))
            .order_by(id_field())
            .limit(5)
            .offset(2)
            .try_build_count()
            .unwrap();
        assert_eq!(
            count_plain.sql,
            "SELECT COUNT(*) FROM users WHERE \"id\" > $1"
        );
        assert_eq!(count_plain.values.len(), 1);

        let count_distinct = SelectBuilder::<TestUser>::new()
            .distinct()
            .filter(Expression::comparison(
                id_field(),
                Operator::Gt,
                Value::new(10),
            ))
            .try_build_count()
            .unwrap();
        assert_eq!(
            count_distinct.sql,
            "SELECT COUNT(*) FROM (SELECT DISTINCT \"id\", \"name\", \"email\" FROM users WHERE \"id\" > $1) AS \"_conservator_count\""
        );
        assert_eq!(count_distinct.values.len(), 1);

        let count_group = SelectBuilder::<TestUser>::new()
            .group_by(name_field())
            .try_build_count()
            .unwrap();
        assert_eq!(
            count_group.sql,
            "SELECT COUNT(*) FROM (SELECT \"id\", \"name\", \"email\" FROM users GROUP BY \"name\") AS \"_conservator_count\""
        );

        let exists_sql = SelectBuilder::<TestUser>::new()
            .filter(Expression::comparison(
                id_field(),
                Operator::Eq,
                Value::new(42),
            ))
            .order_by(id_field())
            .limit(10)
            .try_build_exists()
            .unwrap();
        assert_eq!(
            exists_sql.sql,
            "SELECT EXISTS (SELECT 1 FROM users WHERE \"id\" = $1)"
        );
        assert_eq!(exists_sql.values.len(), 1);

        // Invalid Expression::raw fails try_build / try_build_count / try_build_exists
        assert!(matches!(
            SelectBuilder::<TestUser>::new()
                .filter(Expression::raw("\"id\" = {}", vec![]))
                .try_build(),
            Err(crate::Error::InvalidQuery(_))
        ));
        assert!(matches!(
            SelectBuilder::<TestUser>::new()
                .filter(Expression::raw("\"id\" = {}", vec![]))
                .try_build_count(),
            Err(crate::Error::InvalidQuery(_))
        ));
        assert!(matches!(
            SelectBuilder::<TestUser>::new()
                .filter(Expression::raw("\"id\" = {}", vec![]))
                .try_build_exists(),
            Err(crate::Error::InvalidQuery(_))
        ));
    }

    #[test]
    #[should_panic(expected = "invalid raw SQL template")]
    fn test_select_build_panics_on_invalid_raw_template() {
        let _ = SelectBuilder::<TestUser>::new()
            .filter(Expression::raw("\"id\" = {}", vec![]))
            .build();
    }

    #[test]
    fn test_select_join_auto_qualifies_all_clauses_and_multi_column_on() {
        let user_id: Field<i32> = Field::new("id", "users", true);
        let user_tenant: Field<i32> = Field::new("tenant_id", "users", false);
        let order_user_id: Field<i32> = Field::new("user_id", "orders", false);
        let order_tenant: Field<i32> = Field::new("tenant_id", "orders", false);
        let order_total: Field<i32> = Field::new("total", "orders", false);
        let order_status: Field<String> = Field::new("status", "orders", false);

        let result = SelectBuilder::<TestUser>::new()
            .join(
                "orders",
                order_user_id.eq_col(user_id)
                    & order_tenant.eq_col(user_tenant)
                    & order_status.eq("paid".to_string()),
            )
            .distinct_on(user_id)
            .filter(user_id.gt(10) & order_total.gte(50))
            .group_by(user_id)
            .order_by(user_id.asc())
            .order_by(order_total.desc())
            .limit(20)
            .try_build()
            .unwrap();

        assert_eq!(
            result.sql,
            "SELECT DISTINCT ON (users.\"id\") users.\"id\", users.\"name\", users.\"email\" \
             FROM users \
             INNER JOIN orders ON ((orders.\"user_id\" = users.\"id\" AND orders.\"tenant_id\" = users.\"tenant_id\") AND orders.\"status\" = $1) \
             WHERE (users.\"id\" > $2 AND orders.\"total\" >= $3) \
             GROUP BY users.\"id\" \
             ORDER BY users.\"id\" ASC, orders.\"total\" DESC \
             LIMIT $4"
        );
        assert_eq!(result.values.len(), 4);
    }

    #[test]
    fn test_select_aliases_self_join_and_joined_projection() {
        struct JoinedRow {
            #[allow(dead_code)]
            user_id: i32,
            #[allow(dead_code)]
            user_name: String,
            #[allow(dead_code)]
            parent_name: Option<String>,
        }

        impl Selectable for JoinedRow {
            const COLUMN_NAMES: &'static [&'static str] = &["user_id", "user_name", "parent_name"];
            fn from_row(_row: &crate::Row) -> Result<Self, crate::Error> {
                unimplemented!()
            }
        }

        let id: Field<i32> = Field::new("id", "users", true);
        let name: Field<String> = Field::new("name", "users", false);
        let parent_id: Field<Option<i32>> = Field::new("parent_id", "users", false);

        let sql = SelectBuilder::<TestUser>::new()
            .alias("u")
            .left_join_as(
                "users",
                "parent",
                parent_id.aliased("u").eq_col(id.aliased("parent")),
            )
            .select_column_as(id.aliased("u"), "user_id")
            .select_column(name.aliased("u").select_as("user_name"))
            .select_column_as(name.aliased("parent"), "parent_name")
            .filter(name.aliased("u").eq("Alice".to_string()))
            .order_by(id.aliased("u").asc())
            .returning::<JoinedRow>()
            .try_build()
            .unwrap();

        assert_eq!(
            sql.sql,
            "SELECT \"u\".\"id\" AS \"user_id\", \"u\".\"name\" AS \"user_name\", \"parent\".\"name\" AS \"parent_name\" \
             FROM users AS \"u\" \
             LEFT JOIN users AS \"parent\" ON \"u\".\"parent_id\" = \"parent\".\"id\" \
             WHERE \"u\".\"name\" = $1 \
             ORDER BY \"u\".\"id\" ASC"
        );
        assert_eq!(sql.values.len(), 1);
    }

    #[test]
    fn test_split_inline_alias_and_table_key() {
        assert_eq!(split_inline_alias("projects"), ("projects", None));
        assert_eq!(split_inline_alias("projects p"), ("projects", Some("p")));
        assert_eq!(split_inline_alias("projects AS p"), ("projects", Some("p")));
        assert_eq!(
            split_inline_alias("public.projects as \"P\""),
            ("public.projects", Some("\"P\""))
        );
        assert_eq!(split_inline_alias("ONLY projects"), ("projects", None));
        assert_eq!(split_inline_alias("\"my table\""), ("\"my table\"", None));

        // Only `table alias` / `table AS alias` carry an inline alias
        for other in [
            "projects * p",
            "projects AS p (a, b)",
            "projects p(a, b)",
            "(SELECT 1) x",
            "(VALUES (1)) v",
        ] {
            assert_eq!(split_inline_alias(other), (other, None), "{other}");
        }

        let key = |schema: Option<&str>, name: &str| TableKey {
            schema: schema.map(str::to_string),
            name: name.to_string(),
        };
        assert_eq!(TableKey::parse("projects"), key(None, "projects"));
        assert_eq!(
            TableKey::parse("App.Projects"),
            key(Some("app"), "projects")
        );
        assert_eq!(TableKey::parse("\"My Table\""), key(None, "My Table"));
        assert!(TableKey::parse("app.users").may_match(&TableKey::parse("users")));
        assert!(TableKey::parse("app.users").may_match(&TableKey::parse("APP.users")));
        assert!(!TableKey::parse("app.users").may_match(&TableKey::parse("audit.users")));
        assert!(!TableKey::parse("users").may_match(&TableKey::parse("\"Users\"")));
    }

    #[test]
    fn test_select_explicit_aliases_and_lock_targets_must_exist() {
        let project_id: Field<i32> = Field::new("project_id", "projects", true);
        let user_id: Field<i32> = Field::new("id", "users", true);
        let assert_unknown = |result: Result<SqlResult, crate::Error>| match result {
            Err(crate::Error::InvalidQuery(msg)) => {
                assert!(
                    msg.contains("not a table or alias"),
                    "unexpected message: {msg}"
                )
            }
            other => panic!("expected InvalidQuery, got {other:?}"),
        };

        // An unquoted inline alias folds to lowercase, so `"P"` does not name it
        assert_unknown(
            SelectBuilder::<TestUser>::new()
                .join("projects P", project_id.aliased("P").eq_col(user_id))
                .try_build(),
        );
        assert_unknown(
            SelectBuilder::<TestUser>::new()
                .join("projects P", project_id.eq_col(user_id))
                .for_update_of(["P"])
                .try_build(),
        );
        let ok = SelectBuilder::<TestUser>::new()
            .join("projects P", project_id.aliased("p").eq_col(user_id))
            .for_update_of(["users", "p"])
            .try_build()
            .unwrap();
        assert!(
            ok.sql
                .contains("INNER JOIN projects P ON \"p\".\"project_id\" = users.\"id\""),
            "{}",
            ok.sql
        );

        // Misspelled alias anywhere in the query, including count() / exists()
        let misspelled = || {
            SelectBuilder::<TestUser>::new().alias("u").join_as(
                "projects",
                "p",
                project_id.aliased("p").eq_col(user_id),
            )
        };
        assert_unknown(
            misspelled()
                .filter(user_id.aliased("usr").gt(0))
                .try_build(),
        );
        assert_unknown(
            misspelled()
                .order_by(user_id.aliased("usr").asc())
                .try_build(),
        );
        assert_unknown(
            misspelled()
                .group_by(user_id.aliased("usr"))
                .try_build_count(),
        );
        assert_unknown(
            misspelled()
                .distinct_on(user_id.aliased("usr"))
                .try_build_exists(),
        );
        assert!(
            misspelled()
                .filter(user_id.aliased("u").gt(0))
                .try_build()
                .is_ok()
        );
    }

    #[test]
    fn test_select_tables_in_different_schemas_are_distinct() {
        struct AppUser;
        impl Selectable for AppUser {
            const COLUMN_NAMES: &'static [&'static str] = &["id"];
            fn from_row(_row: &crate::Row) -> Result<Self, crate::Error> {
                Ok(Self)
            }
        }
        #[async_trait::async_trait]
        impl Domain for AppUser {
            const PK_FIELD_NAME: &'static str = "id";
            const TABLE_NAME: &'static str = "app.users";
            type PrimaryKey = i32;
            async fn save<E: Executor>(&self, _executor: &E) -> Result<(), crate::Error> {
                Ok(())
            }
        }

        let app_id: Field<i32> = Field::new("id", "app.users", true);
        let audit_user_id: Field<i32> = Field::new("user_id", "audit.users", false);

        let sql = SelectBuilder::<AppUser>::new()
            .join_as("audit.users", "a", audit_user_id.eq_col(app_id))
            .filter(app_id.gt(0))
            .try_build()
            .unwrap();
        assert_eq!(
            sql.sql,
            "SELECT app.users.\"id\" FROM app.users \
             INNER JOIN audit.users AS \"a\" ON \"a\".\"user_id\" = app.users.\"id\" \
             WHERE app.users.\"id\" > $1"
        );

        // The inline form is allowed too, because the schemas differ
        let inline = SelectBuilder::<AppUser>::new()
            .join("audit.users a", audit_user_id.eq_col(app_id))
            .try_build()
            .unwrap();
        assert!(
            inline
                .sql
                .ends_with("INNER JOIN audit.users a ON a.\"user_id\" = app.users.\"id\""),
            "{}",
            inline.sql
        );

        // A column of an unqualified `users` table could be either one
        let unqualified: Field<i32> = Field::new("id", "users", true);
        assert!(matches!(
            SelectBuilder::<AppUser>::new()
                .join_as("audit.users", "a", audit_user_id.eq_col(app_id))
                .filter(unqualified.gt(0))
                .try_build(),
            Err(crate::Error::InvalidQuery(msg)) if msg.contains("ambiguous")
        ));
    }

    #[test]
    fn test_select_join_as_accepts_non_alias_table_expressions() {
        let user_id: Field<i32> = Field::new("id", "users", true);
        let child_id: Field<i32> = Field::new("id", "projects", true);

        let inherited = SelectBuilder::<TestUser>::new()
            .join_as("projects *", "p", child_id.aliased("p").eq_col(user_id))
            .try_build()
            .unwrap();
        assert!(
            inherited
                .sql
                .ends_with("INNER JOIN projects * AS \"p\" ON \"p\".\"id\" = users.\"id\""),
            "{}",
            inherited.sql
        );

        let derived = SelectBuilder::<TestUser>::new()
            .left_join_as(
                "(SELECT 1 AS id)",
                "x",
                child_id.aliased("x").eq_col(user_id),
            )
            .try_build()
            .unwrap();
        assert!(
            derived
                .sql
                .ends_with("LEFT JOIN (SELECT 1 AS id) AS \"x\" ON \"x\".\"id\" = users.\"id\""),
            "{}",
            derived.sql
        );
    }

    #[test]
    fn test_select_inline_join_alias_resolves_unaliased_fields() {
        let project_id: Field<i32> = Field::new("project_id", "projects", true);
        let project_name: Field<String> = Field::new("name", "projects", false);
        let user_id: Field<i32> = Field::new("id", "users", true);

        let sql = SelectBuilder::<TestUser>::new()
            .join("projects p", project_id.eq_col(user_id))
            .filter(project_name.eq("alpha".to_string()))
            .order_by(project_id.asc())
            .try_build()
            .unwrap();
        assert_eq!(
            sql.sql,
            "SELECT users.\"id\", users.\"name\", users.\"email\" FROM users \
             INNER JOIN projects p ON p.\"project_id\" = users.\"id\" \
             WHERE p.\"name\" = $1 ORDER BY p.\"project_id\" ASC"
        );

        // `AS` form and an explicit `.aliased(...)` on the same relation
        let sql = SelectBuilder::<TestUser>::new()
            .left_join(
                "public.projects AS p",
                project_id.aliased("p").eq_col(user_id),
            )
            .filter(project_name.eq("beta".to_string()))
            .try_build()
            .unwrap();
        assert_eq!(
            sql.sql,
            "SELECT users.\"id\", users.\"name\", users.\"email\" FROM users \
             LEFT JOIN public.projects AS p ON \"p\".\"project_id\" = users.\"id\" \
             WHERE p.\"name\" = $1"
        );

        // `join_as` aliases resolve the same way, as does count()/exists()
        let count = SelectBuilder::<TestUser>::new()
            .alias("u")
            .join_as("projects", "p", project_id.eq_col(user_id))
            .filter(project_name.eq("alpha".to_string()))
            .try_build_count()
            .unwrap();
        assert_eq!(
            count.sql,
            "SELECT COUNT(*) FROM users AS \"u\" INNER JOIN projects AS \"p\" \
             ON \"p\".\"project_id\" = \"u\".\"id\" WHERE \"p\".\"name\" = $1"
        );

        // Unchecked build() resolves the inline alias too
        let built = SelectBuilder::<TestUser>::new()
            .join("projects p", project_id.eq_col(user_id))
            .build();
        assert!(
            built
                .sql
                .ends_with("INNER JOIN projects p ON p.\"project_id\" = users.\"id\"")
        );
    }

    #[test]
    fn test_select_inline_alias_rejected_when_table_repeats() {
        let project_id: Field<i32> = Field::new("project_id", "projects", true);
        let parent_id: Field<Option<i32>> = Field::new("parent_id", "projects", false);
        let user_id: Field<i32> = Field::new("id", "users", true);

        let assert_join_as_hint = |result: Result<SqlResult, crate::Error>| match result {
            Err(crate::Error::InvalidQuery(msg)) => {
                assert!(msg.contains("join_as"), "unexpected message: {msg}")
            }
            other => panic!("expected InvalidQuery, got {other:?}"),
        };

        // Same table joined twice, one with an inline alias
        assert_join_as_hint(
            SelectBuilder::<TestUser>::new()
                .join("projects p", project_id.eq_col(user_id))
                .left_join_as(
                    "projects",
                    "parent",
                    parent_id.aliased("p").eq_col(project_id.aliased("parent")),
                )
                .try_build(),
        );

        // Inline alias on the primary table joined again
        assert_join_as_hint(
            SelectBuilder::<TestUser>::new()
                .join("users other", user_id.eq_col(user_id.aliased("other")))
                .try_build(),
        );
        assert_join_as_hint(
            SelectBuilder::<TestUser>::new()
                .join("users other", user_id.eq_col(user_id.aliased("other")))
                .try_build_count(),
        );

        // join_as with an alias already inside the table string
        assert_join_as_hint(
            SelectBuilder::<TestUser>::new()
                .join_as("projects p", "q", project_id.aliased("q").eq_col(user_id))
                .try_build(),
        );
    }

    #[test]
    fn test_select_self_join_requires_explicit_aliases() {
        let id: Field<i32> = Field::new("id", "users", true);
        let name: Field<String> = Field::new("name", "users", false);
        let email: Field<String> = Field::new("email", "users", false);
        let parent_id: Field<Option<i32>> = Field::new("parent_id", "users", false);

        let self_join = || {
            SelectBuilder::<TestUser>::new().alias("u").left_join_as(
                "users",
                "parent",
                parent_id.aliased("u").eq_col(id.aliased("parent")),
            )
        };
        let assert_ambiguous = |result: Result<SqlResult, crate::Error>| match result {
            Err(crate::Error::InvalidQuery(msg)) => {
                assert!(msg.contains("ambiguous"), "unexpected message: {msg}")
            }
            other => panic!("expected InvalidQuery, got {other:?}"),
        };

        // A user table field without `.aliased(...)` could mean "u" or "parent"
        assert_ambiguous(self_join().filter(name.eq("Alice".to_string())).try_build());
        assert_ambiguous(self_join().order_by(id.asc()).try_build());
        assert_ambiguous(
            self_join()
                .select_column(id.aliased("u"))
                .select_column(name)
                .select_column(email.aliased("u"))
                .try_build(),
        );
        assert_ambiguous(self_join().group_by(id).try_build());
        assert_ambiguous(self_join().distinct_on(id).try_build());
        assert_ambiguous(self_join().filter(id.gt(0)).try_build_count());
        assert_ambiguous(self_join().filter(id.gt(0)).try_build_exists());
        assert_ambiguous(
            SelectBuilder::<TestUser>::new()
                .alias("u")
                .left_join_as("users", "parent", parent_id.eq_col(id.aliased("parent")))
                .try_build(),
        );

        // Also when the primary table has no alias of its own
        assert_ambiguous(
            SelectBuilder::<TestUser>::new()
                .left_join_as("users", "parent", parent_id.eq_col(id.aliased("parent")))
                .try_build(),
        );

        // Default projection and default row lock still target the primary table
        let locked = self_join()
            .filter(name.aliased("parent").eq("Root".to_string()))
            .for_update()
            .try_build()
            .unwrap();
        assert!(locked.sql.ends_with("FOR UPDATE OF \"u\""));
        let ok = self_join()
            .filter(name.aliased("parent").eq("Root".to_string()))
            .try_build()
            .unwrap();
        assert_eq!(
            ok.sql,
            "SELECT \"u\".\"id\", \"u\".\"name\", \"u\".\"email\" FROM users AS \"u\" \
             LEFT JOIN users AS \"parent\" ON \"u\".\"parent_id\" = \"parent\".\"id\" \
             WHERE \"parent\".\"name\" = $1"
        );
    }

    #[test]
    #[should_panic(expected = "ambiguous")]
    fn test_select_build_panics_on_ambiguous_self_join_column() {
        let id: Field<i32> = Field::new("id", "users", true);
        let parent_id: Field<Option<i32>> = Field::new("parent_id", "users", false);
        let _ = SelectBuilder::<TestUser>::new()
            .alias("u")
            .left_join_as("users", "parent", parent_id.eq_col(id.aliased("parent")))
            .build();
    }

    #[test]
    fn test_select_join_count_exists_and_aliased_row_lock() {
        let user_id: Field<i32> = Field::new("id", "users", true);
        let order_user_id: Field<i32> = Field::new("user_id", "orders", false);

        let count_sql = SelectBuilder::<TestUser>::new()
            .alias("u")
            .join_as("orders", "o", order_user_id.aliased("o").eq_col(user_id))
            .distinct()
            .filter(user_id.gt(0))
            .try_build_count()
            .unwrap();
        assert_eq!(
            count_sql.sql,
            "SELECT COUNT(*) FROM (SELECT DISTINCT \"u\".\"id\", \"u\".\"name\", \"u\".\"email\" \
             FROM users AS \"u\" INNER JOIN orders AS \"o\" ON \"o\".\"user_id\" = \"u\".\"id\" \
             WHERE \"u\".\"id\" > $1) AS \"_conservator_count\""
        );

        let exists_sql = SelectBuilder::<TestUser>::new()
            .alias("u")
            .join_as("orders", "o", order_user_id.aliased("o").eq_col(user_id))
            .filter(user_id.eq(1))
            .try_build_exists()
            .unwrap();
        assert_eq!(
            exists_sql.sql,
            "SELECT EXISTS (SELECT 1 FROM users AS \"u\" INNER JOIN orders AS \"o\" \
             ON \"o\".\"user_id\" = \"u\".\"id\" WHERE \"u\".\"id\" = $1)"
        );

        // Aliased primary table default lock targets "u", and LEFT JOIN nullable alias "o" is rejected
        let locked = SelectBuilder::<TestUser>::new()
            .alias("u")
            .left_join_as("orders", "o", order_user_id.aliased("o").eq_col(user_id))
            .for_update_skip_locked()
            .try_build()
            .unwrap();
        assert!(locked.sql.ends_with("FOR UPDATE OF \"u\" SKIP LOCKED"));

        let err_nullable = SelectBuilder::<TestUser>::new()
            .alias("u")
            .left_join_as("orders", "o", order_user_id.aliased("o").eq_col(user_id))
            .for_update_of(["o"])
            .try_build()
            .unwrap_err();
        assert!(matches!(err_nullable, crate::Error::InvalidQuery(_)));

        let err_right_primary = SelectBuilder::<TestUser>::new()
            .alias("u")
            .right_join_as("orders", "o", order_user_id.aliased("o").eq_col(user_id))
            .for_update()
            .try_build()
            .unwrap_err();
        assert!(matches!(err_right_primary, crate::Error::InvalidQuery(_)));
    }

    #[test]
    fn test_select_join_and_projection_validation_errors() {
        let user_id: Field<i32> = Field::new("id", "users", true);
        let order_id: Field<i32> = Field::new("id", "orders", true);

        // Empty or NUL primary alias
        assert!(matches!(
            SelectBuilder::<TestUser>::new().alias("").try_build(),
            Err(crate::Error::InvalidQuery(_))
        ));
        assert!(matches!(
            SelectBuilder::<TestUser>::new().alias("u\0").try_build(),
            Err(crate::Error::InvalidQuery(_))
        ));

        // Empty or NUL JOIN table or alias
        assert!(matches!(
            SelectBuilder::<TestUser>::new()
                .join("  ", user_id.eq(1))
                .try_build(),
            Err(crate::Error::InvalidQuery(_))
        ));
        assert!(matches!(
            SelectBuilder::<TestUser>::new()
                .join_as("orders", "", user_id.eq(1))
                .try_build(),
            Err(crate::Error::InvalidQuery(_))
        ));

        // Duplicate table / alias without distinct alias (e.g. unaliased self-join)
        assert!(matches!(
            SelectBuilder::<TestUser>::new()
                .join("users", user_id.eq_col(user_id))
                .try_build(),
            Err(crate::Error::InvalidQuery(_))
        ));
        assert!(matches!(
            SelectBuilder::<TestUser>::new()
                .alias("u")
                .join_as("orders", "u", order_id.aliased("u").eq_col(user_id))
                .try_build(),
            Err(crate::Error::InvalidQuery(_))
        ));

        // Duplicate output column name in SELECT projection
        assert!(matches!(
            SelectBuilder::<TestUser>::new()
                .join("orders", order_id.eq_col(user_id))
                .select_column(user_id)
                .select_column(order_id)
                .try_build(),
            Err(crate::Error::InvalidQuery(_))
        ));

        // Explicit SELECT projection missing Returning::COLUMN_NAMES columns
        assert!(matches!(
            SelectBuilder::<TestUser>::new()
                .select_column(user_id)
                .try_build(),
            Err(crate::Error::InvalidQuery(_))
        ));

        // Empty / NUL column alias
        assert!(matches!(
            SelectBuilder::<TestUser>::new()
                .select_column_as(user_id, "")
                .try_build(),
            Err(crate::Error::InvalidQuery(_))
        ));
    }
}
