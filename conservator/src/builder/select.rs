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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct RowLock {
    strength: RowLockStrength,
    wait: RowLockWait,
}

impl RowLock {
    fn to_sql(self) -> String {
        format!("{}{}", self.strength.to_sql(), self.wait.to_sql_suffix())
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
    /// Should be executed inside a transaction so locks remain held until commit or rollback.
    pub fn lock(mut self, strength: RowLockStrength, wait: RowLockWait) -> Self {
        self.row_lock = Some(RowLock { strength, wait });
        self
    }

    /// Add `FOR UPDATE` row-level lock (waits on conflicting locks).
    pub fn for_update(self) -> Self {
        self.lock(RowLockStrength::Update, RowLockWait::Wait)
    }

    /// Add `FOR UPDATE SKIP LOCKED` row-level lock (ideal for job/task queues).
    pub fn for_update_skip_locked(self) -> Self {
        self.lock(RowLockStrength::Update, RowLockWait::SkipLocked)
    }

    /// Add `FOR UPDATE NOWAIT` row-level lock (fails immediately if rows are locked).
    pub fn for_update_nowait(self) -> Self {
        self.lock(RowLockStrength::Update, RowLockWait::NoWait)
    }

    /// Add `FOR NO KEY UPDATE` row-level lock.
    pub fn for_no_key_update(self) -> Self {
        self.lock(RowLockStrength::NoKeyUpdate, RowLockWait::Wait)
    }

    /// Add `FOR SHARE` row-level lock.
    pub fn for_share(self) -> Self {
        self.lock(RowLockStrength::Share, RowLockWait::Wait)
    }

    /// Add `FOR KEY SHARE` row-level lock.
    pub fn for_key_share(self) -> Self {
        self.lock(RowLockStrength::KeyShare, RowLockWait::Wait)
    }

    /// 构建完整的 SQL 查询
    ///
    /// 返回包含 SQL 字符串和参数值的 SqlResult
    pub fn build(self) -> SqlResult {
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

        // LIMIT 子句
        if let Some(limit) = self.limit {
            sql_parts.push(format!("LIMIT {}", limit));
        }

        // OFFSET 子句
        if let Some(offset) = self.offset {
            sql_parts.push(format!("OFFSET {}", offset));
        }

        // Row-level locking clause (PostgreSQL places FOR ... after LIMIT/OFFSET)
        if let Some(row_lock) = self.row_lock {
            sql_parts.push(row_lock.to_sql());
        }

        let _ = param_idx; // 消除未使用警告

        SqlResult {
            sql: sql_parts.join(" "),
            values: all_values,
        }
    }

    /// 执行查询并返回单个结果
    pub async fn one<E: Executor>(self, executor: &E) -> Result<Returning, crate::Error>
    where
        Returning: Selectable,
    {
        let sql_result = self.build();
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
        let sql_result = self.build();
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
        let sql_result = self.build();
        let prepared = super::PreparedParams::new(sql_result.values)?;
        let param_refs = prepared.as_params();

        // 执行查询（使用 query，如果没有行则返回 None）
        let rows = executor.query_opt(&sql_result.sql, &param_refs).await?;
        match rows {
            Some(row) => Ok(Some(Returning::from_row(&row)?)),
            None => Ok(None),
        }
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
            "SELECT \"id\", \"name\", \"email\" FROM users LIMIT 10 OFFSET 20"
        );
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
            "SELECT \"id\", \"name\", \"email\" FROM users WHERE \"id\" > $1 ORDER BY \"name\" DESC LIMIT 50 OFFSET 100"
        );
        assert_eq!(result.values.len(), 1);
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
            "SELECT \"id\", \"name\", \"email\" FROM users ORDER BY random() LIMIT 10"
        );
        assert!(result.values.is_empty());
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
            format!("{} FOR UPDATE", base)
        );
        assert_eq!(
            SelectBuilder::<TestUser>::new()
                .for_update_skip_locked()
                .build()
                .sql,
            format!("{} FOR UPDATE SKIP LOCKED", base)
        );
        assert_eq!(
            SelectBuilder::<TestUser>::new()
                .for_update_nowait()
                .build()
                .sql,
            format!("{} FOR UPDATE NOWAIT", base)
        );
        assert_eq!(
            SelectBuilder::<TestUser>::new()
                .for_no_key_update()
                .build()
                .sql,
            format!("{} FOR NO KEY UPDATE", base)
        );
        assert_eq!(
            SelectBuilder::<TestUser>::new().for_share().build().sql,
            format!("{} FOR SHARE", base)
        );
        assert_eq!(
            SelectBuilder::<TestUser>::new().for_key_share().build().sql,
            format!("{} FOR KEY SHARE", base)
        );
        assert_eq!(
            SelectBuilder::<TestUser>::new()
                .lock(RowLockStrength::NoKeyUpdate, RowLockWait::SkipLocked)
                .build()
                .sql,
            format!("{} FOR NO KEY UPDATE SKIP LOCKED", base)
        );
        assert_eq!(
            SelectBuilder::<TestUser>::new()
                .lock(RowLockStrength::Share, RowLockWait::NoWait)
                .build()
                .sql,
            format!("{} FOR SHARE NOWAIT", base)
        );
        assert_eq!(
            SelectBuilder::<TestUser>::new()
                .lock(RowLockStrength::KeyShare, RowLockWait::SkipLocked)
                .build()
                .sql,
            format!("{} FOR KEY SHARE SKIP LOCKED", base)
        );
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
            .build();
        assert_eq!(
            result.sql,
            "SELECT \"id\" FROM users WHERE \"id\" > $1 ORDER BY \"id\" ASC LIMIT 10 OFFSET 5 FOR UPDATE SKIP LOCKED"
        );
        assert_eq!(result.values.len(), 1);
    }
}
