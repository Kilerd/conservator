use std::marker::PhantomData;

use crate::{Domain, Executor, Expression, FieldInfo, Selectable, SqlResult, Value};

use super::{IntoOrderByExpr, JoinClause, JoinType, OrderByExpr};

/// SELECT 查询构建器
///
/// 用于构建类型安全的 SELECT 查询
///
/// # Example
/// ```ignore
/// let result = SelectBuilder::<User>::new()
///     .filter(User::COLUMNS.id.eq(1))
///     .order_by(User::COLUMNS.id)  // 默认升序
///     .order_by(User::COLUMNS.name.desc())  // 显式降序
///     .limit(10)
///     .build();
/// ```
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

/// Extract the relation reference name (alias if present, otherwise unqualified table name)
/// from a `FROM` / `JOIN` table expression, respecting double-quoted PostgreSQL identifiers
/// that may contain whitespace, dots, or escaped `""` quotes (e.g. `"jobs"`, `"public.jobs"`,
/// `"jobs j"`, `"public.jobs AS j"`, `"\"my table\""`, `"public.\"my.table\""`, or
/// `"\"my schema\".\"my table\" AS \"my alias\""`).
fn effective_relation_name(table_expr: &str) -> &str {
    let trimmed = table_expr.trim();
    if trimmed.is_empty() {
        return trimmed;
    }

    // 1. Scan whitespace-separated tokens outside double quotes and keep the last token
    //    (which is the alias when present, or the schema-qualified/unqualified table name).
    let bytes = trimmed.as_bytes();
    let len = bytes.len();
    let mut i = 0;
    let mut last_token_start = 0;
    let mut last_token_end = len;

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
        last_token_start = tok_start;
        last_token_end = i;
    }

    let last_token = &trimmed[last_token_start..last_token_end];

    // 2. Strip any schema prefix by finding the last `.` outside double quotes.
    let tok_bytes = last_token.as_bytes();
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

    &last_token[after_last_dot..]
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

impl RowLock {
    fn to_sql(&self, primary_table: &str) -> Result<String, crate::Error> {
        let of_clause = match &self.of_tables {
            None => effective_relation_name(primary_table).to_string(),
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

    fn to_sql_unchecked(&self, primary_table: &str) -> String {
        let of_clause = match &self.of_tables {
            Some(tables) if !tables.is_empty() => tables
                .iter()
                .map(|t| format!("\"{}\"", t.replace('"', "\"\"")))
                .collect::<Vec<_>>()
                .join(", "),
            // Never silently drop row locking in unchecked `build()` if an empty `OF` list
            // was passed; fall back to locking the primary table (matching `.lock()`).
            _ => effective_relation_name(primary_table).to_string(),
        };
        format!(
            "{} OF {}{}",
            self.strength.to_sql(),
            of_clause,
            self.wait.to_sql_suffix()
        )
    }
}

#[derive(Debug)]
pub struct SelectBuilder<CoreDomain: Domain, Returning: Selectable = CoreDomain> {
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

    /// 添加 INNER JOIN
    pub fn join(mut self, table: &str, on: Expression) -> Self {
        self.joins.push(JoinClause {
            join_type: JoinType::Inner,
            table: table.to_string(),
            on,
        });
        self
    }

    /// 添加 LEFT JOIN
    pub fn left_join(mut self, table: &str, on: Expression) -> Self {
        self.joins.push(JoinClause {
            join_type: JoinType::Left,
            table: table.to_string(),
            on,
        });
        self
    }

    /// 添加 RIGHT JOIN
    pub fn right_join(mut self, table: &str, on: Expression) -> Self {
        self.joins.push(JoinClause {
            join_type: JoinType::Right,
            table: table.to_string(),
            on,
        });
        self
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

        let primary_rel = normalize_relation_name(effective_relation_name(T::TABLE_NAME));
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
            let joined_rel = normalize_relation_name(effective_relation_name(&join.table));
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

    fn try_build_inner(
        self,
        lock_sql: Option<String>,
        limit: Option<i64>,
        offset: Option<i64>,
    ) -> Result<SqlResult, crate::Error> {
        let mut sql_parts = Vec::new();
        let mut all_values: Vec<Value> = Vec::new();
        let mut param_idx = 1usize;

        // SELECT 子句 - 使用 Returning 的列名
        let columns = Returning::COLUMN_NAMES
            .iter()
            .map(|name| format!("\"{}\"", name))
            .collect::<Vec<_>>()
            .join(", ");

        let distinct_clause = match &self.distinct {
            DistinctMode::None => String::new(),
            DistinctMode::All => "DISTINCT ".to_string(),
            DistinctMode::On(fields) => {
                let field_names = fields
                    .iter()
                    .map(|f| f.quoted_name())
                    .collect::<Vec<_>>()
                    .join(", ");
                format!("DISTINCT ON ({}) ", field_names)
            }
        };

        sql_parts.push(format!(
            "SELECT {}{} FROM {}",
            distinct_clause,
            columns,
            T::TABLE_NAME
        ));

        // JOIN 子句
        for join in self.joins {
            let (on_sql, on_values, next_idx) = join.on.try_build_with_offset(param_idx)?;
            sql_parts.push(format!(
                "{} {} ON {}",
                join.join_type.to_sql(),
                join.table,
                on_sql
            ));
            all_values.extend(on_values);
            param_idx = next_idx;
        }

        // WHERE 子句
        if let Some(expr) = self.filter_expr {
            let (where_sql, where_values, next_idx) = expr.try_build_with_offset(param_idx)?;
            sql_parts.push(format!("WHERE {}", where_sql));
            all_values.extend(where_values);
            param_idx = next_idx;
        }

        // GROUP BY 子句
        if !self.group_by.is_empty() {
            let group_by_cols = self
                .group_by
                .iter()
                .map(|f| f.quoted_name())
                .collect::<Vec<_>>()
                .join(", ");
            sql_parts.push(format!("GROUP BY {}", group_by_cols));
        }

        // ORDER BY 子句
        if !self.order_by.is_empty() {
            let order_by_cols = self
                .order_by
                .iter()
                .map(|expr| expr.to_sql())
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

        Ok(SqlResult {
            sql: sql_parts.join(" "),
            values: all_values,
        })
    }

    fn build_inner(
        self,
        lock_sql: Option<String>,
        limit: Option<i64>,
        offset: Option<i64>,
    ) -> SqlResult {
        let mut sql_parts = Vec::new();
        let mut all_values: Vec<Value> = Vec::new();
        let mut param_idx = 1usize;

        // SELECT 子句 - 使用 Returning 的列名
        let columns = Returning::COLUMN_NAMES
            .iter()
            .map(|name| format!("\"{}\"", name))
            .collect::<Vec<_>>()
            .join(", ");

        let distinct_clause = match &self.distinct {
            DistinctMode::None => String::new(),
            DistinctMode::All => "DISTINCT ".to_string(),
            DistinctMode::On(fields) => {
                let field_names = fields
                    .iter()
                    .map(|f| f.quoted_name())
                    .collect::<Vec<_>>()
                    .join(", ");
                format!("DISTINCT ON ({}) ", field_names)
            }
        };

        sql_parts.push(format!(
            "SELECT {}{} FROM {}",
            distinct_clause,
            columns,
            T::TABLE_NAME
        ));

        // JOIN 子句
        for join in self.joins {
            let (on_sql, on_values, next_idx) = join.on.build_with_offset(param_idx);
            sql_parts.push(format!(
                "{} {} ON {}",
                join.join_type.to_sql(),
                join.table,
                on_sql
            ));
            all_values.extend(on_values);
            param_idx = next_idx;
        }

        // WHERE 子句
        if let Some(expr) = self.filter_expr {
            let (where_sql, where_values, next_idx) = expr.build_with_offset(param_idx);
            sql_parts.push(format!("WHERE {}", where_sql));
            all_values.extend(where_values);
            param_idx = next_idx;
        }

        // GROUP BY 子句
        if !self.group_by.is_empty() {
            let group_by_cols = self
                .group_by
                .iter()
                .map(|f| f.quoted_name())
                .collect::<Vec<_>>()
                .join(", ");
            sql_parts.push(format!("GROUP BY {}", group_by_cols));
        }

        // ORDER BY 子句
        if !self.order_by.is_empty() {
            let order_by_cols = self
                .order_by
                .iter()
                .map(|expr| expr.to_sql())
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
        let mut all_values: Vec<Value> = Vec::new();
        let mut param_idx = 1usize;
        let needs_subquery =
            !matches!(self.distinct, DistinctMode::None) || !self.group_by.is_empty();

        let mut clause_parts = Vec::new();
        for join in self.joins {
            let (on_sql, on_values, next_idx) = join.on.try_build_with_offset(param_idx)?;
            clause_parts.push(format!(
                "{} {} ON {}",
                join.join_type.to_sql(),
                join.table,
                on_sql
            ));
            all_values.extend(on_values);
            param_idx = next_idx;
        }

        if let Some(expr) = self.filter_expr {
            let (where_sql, where_values, next_idx) = expr.try_build_with_offset(param_idx)?;
            clause_parts.push(format!("WHERE {}", where_sql));
            all_values.extend(where_values);
            param_idx = next_idx;
        }

        if !self.group_by.is_empty() {
            let group_by_cols = self
                .group_by
                .iter()
                .map(|f| f.quoted_name())
                .collect::<Vec<_>>()
                .join(", ");
            clause_parts.push(format!("GROUP BY {}", group_by_cols));
        }

        let _ = param_idx;

        let tail = if clause_parts.is_empty() {
            String::new()
        } else {
            format!(" {}", clause_parts.join(" "))
        };

        let sql = if needs_subquery {
            let columns = Returning::COLUMN_NAMES
                .iter()
                .map(|name| format!("\"{}\"", name))
                .collect::<Vec<_>>()
                .join(", ");
            let distinct_clause = match &self.distinct {
                DistinctMode::None => String::new(),
                DistinctMode::All => "DISTINCT ".to_string(),
                DistinctMode::On(fields) => {
                    let field_names = fields
                        .iter()
                        .map(|f| f.quoted_name())
                        .collect::<Vec<_>>()
                        .join(", ");
                    format!("DISTINCT ON ({}) ", field_names)
                }
            };
            format!(
                "SELECT COUNT(*) FROM (SELECT {}{} FROM {}{}) AS \"_conservator_count\"",
                distinct_clause,
                columns,
                T::TABLE_NAME,
                tail
            )
        } else {
            format!("SELECT COUNT(*) FROM {}{}", T::TABLE_NAME, tail)
        };

        Ok(SqlResult {
            sql,
            values: all_values,
        })
    }

    fn try_build_exists(self) -> Result<SqlResult, crate::Error> {
        let mut all_values: Vec<Value> = Vec::new();
        let mut param_idx = 1usize;
        let mut clause_parts = Vec::new();

        for join in self.joins {
            let (on_sql, on_values, next_idx) = join.on.try_build_with_offset(param_idx)?;
            clause_parts.push(format!(
                "{} {} ON {}",
                join.join_type.to_sql(),
                join.table,
                on_sql
            ));
            all_values.extend(on_values);
            param_idx = next_idx;
        }

        if let Some(expr) = self.filter_expr {
            let (where_sql, where_values, next_idx) = expr.try_build_with_offset(param_idx)?;
            clause_parts.push(format!("WHERE {}", where_sql));
            all_values.extend(where_values);
            param_idx = next_idx;
        }

        if !self.group_by.is_empty() {
            let group_by_cols = self
                .group_by
                .iter()
                .map(|f| f.quoted_name())
                .collect::<Vec<_>>()
                .join(", ");
            clause_parts.push(format!("GROUP BY {}", group_by_cols));
        }

        let _ = param_idx;

        let tail = if clause_parts.is_empty() {
            String::new()
        } else {
            format!(" {}", clause_parts.join(" "))
        };

        Ok(SqlResult {
            sql: format!("SELECT EXISTS (SELECT 1 FROM {}{})", T::TABLE_NAME, tail),
            values: all_values,
        })
    }

    /// Validate and build the complete SQL query.
    ///
    /// Returns [`crate::Error::InvalidQuery`] if an invalid combination is detected
    /// (for example, row-level locking combined with `DISTINCT`, `GROUP BY`, or the
    /// nullable side of an outer join, an invalid `OF` target table list, an invalid
    /// [`Expression::raw`] placeholder count, or a `LIMIT`/`OFFSET` exceeding PostgreSQL
    /// `BIGINT` range).
    ///
    /// [`Self::one`], [`Self::all`], and [`Self::optional`] call this method automatically.
    pub fn try_build(self) -> Result<SqlResult, crate::Error> {
        self.validate_row_lock()?;
        let (limit, offset) = self.resolve_limit_offset_checked()?;
        let lock_sql = match &self.row_lock {
            Some(row_lock) => Some(row_lock.to_sql(T::TABLE_NAME)?),
            None => None,
        };
        self.try_build_inner(lock_sql, limit, offset)
    }

    /// 构建完整的 SQL 查询
    ///
    /// 返回包含 SQL 字符串和参数值的 SqlResult。
    /// 如需在构建阶段校验行锁与 `DISTINCT` / `GROUP BY` / 外连接的组合限制，请使用 [`Self::try_build`]。
    ///
    /// Note: `build()` does not return `Result`; if an empty `lock_of([])` / `for_update_of([])`
    /// list was supplied, `build()` falls back to `OF <primary_table>` so row locking is never
    /// silently dropped (whereas [`Self::try_build`], [`Self::one`], [`Self::all`], and
    /// [`Self::optional`] return [`crate::Error::InvalidQuery`]).
    ///
    /// # Panics
    ///
    /// Panics if any [`Expression::raw`] filter or join predicate is invalid (for example
    /// placeholder mismatch, comments, or unbalanced parentheses). Use [`Self::try_build`] to
    /// receive [`crate::Error::InvalidQuery`] instead of panicking.
    pub fn build(self) -> SqlResult {
        let limit = self.limit.map(|v| i64::try_from(v).unwrap_or(i64::MAX));
        let offset = self.offset.map(|v| i64::try_from(v).unwrap_or(i64::MAX));
        let lock_sql = self
            .row_lock
            .as_ref()
            .map(|row_lock| row_lock.to_sql_unchecked(T::TABLE_NAME));
        self.build_inner(lock_sql, limit, offset)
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
            "SELECT \"id\", \"name\", \"email\" FROM users INNER JOIN projects ON \"project_id\" = $1 FOR UPDATE OF users SKIP LOCKED"
        );

        let on2 = Expression::comparison(
            FieldInfo::new("project_id", "projects", true),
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
            "SELECT \"id\", \"name\", \"email\" FROM users INNER JOIN projects p ON \"project_id\" = $1 FOR UPDATE OF \"users\", \"p\" NOWAIT"
        );

        let for_update_of = SelectBuilder::<TestUser>::new()
            .for_update_of(["users"])
            .try_build()
            .unwrap();
        assert_eq!(
            for_update_of.sql,
            "SELECT \"id\", \"name\", \"email\" FROM users FOR UPDATE OF \"users\""
        );

        // Table name quoting prevents injection via explicit lock_of
        let quoted_of = SelectBuilder::<TestUser>::new()
            .for_update_of(["users\"; DROP TABLE users; --"])
            .try_build()
            .unwrap();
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
}
