use std::marker::PhantomData;

use crate::builder::{
    IntoOrderByExpr, IntoOrderedField, Order, OrderByExpr, OrderedField, SelectColumn,
};
use crate::expression::{Expression, FieldInfo, Operator};
use crate::value::{IntoValue, Value};

/// Marker trait defining type-safe column pairs for column-to-column comparisons
/// (such as [`Field::eq_col`] in `JOIN ... ON` clauses).
///
/// Permits comparing:
/// - `Field<T>` with `Field<T>`
/// - `Field<Option<T>>` with `Field<T>` (e.g. a nullable foreign key joining a non-null primary key)
/// - `Field<T>` with `Field<Option<T>>`
/// - `Field<Option<T>>` with `Field<Option<T>>`
///
/// while rejecting unrelated column types (e.g. `Field<i32>` vs `Field<String>`) at compile time.
///
/// The comparison uses plain SQL operators, so `NULL` never equals anything: when either side is
/// `NULL` the predicate is not true (see [`Field::eq_col`]).
pub trait CompatibleField<Other> {
    /// Extract the [`FieldInfo`] of the right-hand field.
    fn other_field_info(other: Other) -> FieldInfo;
}

impl<T> CompatibleField<Field<T>> for Field<T> {
    fn other_field_info(other: Field<T>) -> FieldInfo {
        other.info()
    }
}

impl<T> CompatibleField<Field<T>> for Field<Option<T>> {
    fn other_field_info(other: Field<T>) -> FieldInfo {
        other.info()
    }
}

impl<T> CompatibleField<Field<Option<T>>> for Field<T> {
    fn other_field_info(other: Field<Option<T>>) -> FieldInfo {
        other.info()
    }
}

impl<T> CompatibleField<&Field<T>> for Field<T> {
    fn other_field_info(other: &Field<T>) -> FieldInfo {
        other.info()
    }
}

impl<T> CompatibleField<&Field<T>> for Field<Option<T>> {
    fn other_field_info(other: &Field<T>) -> FieldInfo {
        other.info()
    }
}

impl<T> CompatibleField<&Field<Option<T>>> for Field<T> {
    fn other_field_info(other: &Field<Option<T>>) -> FieldInfo {
        other.info()
    }
}

/// 表示数据库表中一个字段的元信息
///
/// `T` 是字段的 Rust 类型，用于类型安全的查询构建
#[derive(Debug)]
pub struct Field<T> {
    /// 字段名（对应 Rust 结构体字段名）
    pub name: &'static str,
    /// 数据库表名
    pub table: &'static str,
    /// 是否为主键
    pub is_primary_key: bool,
    /// 可选表别名（用于带别名的 JOIN / 自连接查询）
    alias: Option<&'static str>,
    _marker: PhantomData<T>,
}

// 手动实现 Clone 和 Copy，不要求 T: Clone/Copy
// 因为 PhantomData<T> 可以独立实现 Clone/Copy
impl<T> Clone for Field<T> {
    fn clone(&self) -> Self {
        *self
    }
}

impl<T> Copy for Field<T> {}

impl<T> Field<T> {
    /// 创建一个新的 Field 实例
    pub const fn new(name: &'static str, table: &'static str, is_primary_key: bool) -> Self {
        Self {
            name,
            table,
            is_primary_key,
            alias: None,
            _marker: PhantomData,
        }
    }

    /// Return a copy of this field qualified with the given SQL table alias (for aliased JOINs
    /// and self-joins).
    ///
    /// # Example
    /// ```ignore
    /// let c_parent = Category::COLUMNS.parent_id.aliased("c");
    /// let p_id = Category::COLUMNS.id.aliased("p");
    /// let on = c_parent.eq_col(p_id);
    /// // SQL: "c"."parent_id" = "p"."id"
    /// ```
    pub const fn aliased(&self, alias: &'static str) -> Self {
        Self {
            name: self.name,
            table: self.table,
            is_primary_key: self.is_primary_key,
            alias: Some(alias),
            _marker: PhantomData,
        }
    }

    /// Return the explicit table alias if set via [`Self::aliased`].
    pub const fn table_alias(&self) -> Option<&'static str> {
        self.alias
    }

    /// Create a [`SelectColumn`] selecting this field under an explicit output alias (`AS "alias"`).
    ///
    /// Pair with [`crate::SelectBuilder::select_column`] / [`crate::SelectBuilder::select_columns`]
    /// and [`crate::SelectBuilder::returning`] when projecting columns from joined tables.
    pub fn select_as(&self, alias: impl Into<String>) -> SelectColumn {
        SelectColumn::with_alias(self.info(), alias)
    }

    /// 返回带引号的列名，用于 SQL 查询
    pub fn quoted_name(&self) -> String {
        format!("\"{}\"", self.name)
    }

    /// 返回带表名（或表别名）前缀的完整列引用
    pub fn qualified_name(&self) -> String {
        self.info().qualified_name()
    }

    /// 转换为不带泛型的 FieldInfo
    pub fn info(&self) -> FieldInfo {
        let info = FieldInfo::new(self.name, self.table, self.is_primary_key);
        match self.alias {
            Some(alias) => info.aliased(alias),
            None => info,
        }
    }

    /// Create a type-safe column-to-column equality comparison (`left = right`), typically used
    /// in `JOIN ... ON` predicates.
    ///
    /// Accepts `Field<T>`, `Field<Option<T>>` (matching a nullable foreign key against a non-null
    /// primary key and vice versa), or references to them, while rejecting mismatched column types
    /// at compile time.
    ///
    /// Compose multiple column predicates with `&` / `|` for multi-column `ON` conditions:
    /// ```ignore
    /// let on = Order::COLUMNS.user_id.eq_col(User::COLUMNS.id)
    ///     & Order::COLUMNS.tenant_id.eq_col(User::COLUMNS.tenant_id);
    /// ```
    ///
    /// # `NULL` semantics
    ///
    /// This renders SQL `=`, and `NULL = <anything>` is `NULL`, not true. Comparing two
    /// `Field<Option<T>>` columns therefore never matches rows where both keys are `NULL`: an
    /// `INNER JOIN` drops them and a `LEFT JOIN` leaves the right-hand side `NULL`. For a
    /// `NULL`-safe comparison, write the predicate with [`Expression::raw`](crate::Expression::raw)
    /// and qualify the columns yourself:
    /// ```ignore
    /// Expression::raw("\"a\".\"parent_id\" IS NOT DISTINCT FROM \"b\".\"parent_id\"", vec![])
    /// ```
    pub fn eq_col<R>(&self, other: R) -> Expression
    where
        Self: CompatibleField<R>,
    {
        Expression::column_comparison(
            self.info(),
            Operator::Eq,
            <Self as CompatibleField<R>>::other_field_info(other),
        )
    }

    /// Create a type-safe column-to-column inequality comparison (`left != right`).
    pub fn ne_col<R>(&self, other: R) -> Expression
    where
        Self: CompatibleField<R>,
    {
        Expression::column_comparison(
            self.info(),
            Operator::Ne,
            <Self as CompatibleField<R>>::other_field_info(other),
        )
    }

    /// Create a type-safe column-to-column greater-than comparison (`left > right`).
    pub fn gt_col<R>(&self, other: R) -> Expression
    where
        Self: CompatibleField<R>,
    {
        Expression::column_comparison(
            self.info(),
            Operator::Gt,
            <Self as CompatibleField<R>>::other_field_info(other),
        )
    }

    /// Create a type-safe column-to-column less-than comparison (`left < right`).
    pub fn lt_col<R>(&self, other: R) -> Expression
    where
        Self: CompatibleField<R>,
    {
        Expression::column_comparison(
            self.info(),
            Operator::Lt,
            <Self as CompatibleField<R>>::other_field_info(other),
        )
    }

    /// Create a type-safe column-to-column greater-than-or-equal comparison (`left >= right`).
    pub fn gte_col<R>(&self, other: R) -> Expression
    where
        Self: CompatibleField<R>,
    {
        Expression::column_comparison(
            self.info(),
            Operator::Gte,
            <Self as CompatibleField<R>>::other_field_info(other),
        )
    }

    /// Create a type-safe column-to-column less-than-or-equal comparison (`left <= right`).
    pub fn lte_col<R>(&self, other: R) -> Expression
    where
        Self: CompatibleField<R>,
    {
        Expression::column_comparison(
            self.info(),
            Operator::Lte,
            <Self as CompatibleField<R>>::other_field_info(other),
        )
    }

    /// 创建升序排序
    ///
    /// ```ignore
    /// User::select()
    ///     .order_by(User::COLUMNS.name.asc())
    ///     .all(&pool)
    /// ```
    pub fn asc(&self) -> OrderedField {
        OrderedField::new(self.info(), Order::Asc)
    }

    /// 创建降序排序
    ///
    /// ```ignore
    /// User::select()
    ///     .order_by(User::COLUMNS.created_at.desc())
    ///     .all(&pool)
    /// ```
    pub fn desc(&self) -> OrderedField {
        OrderedField::new(self.info(), Order::Desc)
    }
}

// Field<T> 默认升序排序
impl<T> IntoOrderedField for Field<T> {
    fn into_ordered_field(self) -> OrderedField {
        OrderedField::new(self.info(), Order::Asc)
    }
}

impl<T> IntoOrderedField for &Field<T> {
    fn into_ordered_field(self) -> OrderedField {
        OrderedField::new(self.info(), Order::Asc)
    }
}

// Field<T> 转换为 OrderByExpr（新接口）
impl<T> IntoOrderByExpr for Field<T> {
    fn into_order_by_expr(self) -> OrderByExpr {
        OrderByExpr::Field(OrderedField::new(self.info(), Order::Asc))
    }
}

impl<T> IntoOrderByExpr for &Field<T> {
    fn into_order_by_expr(self) -> OrderByExpr {
        OrderByExpr::Field(OrderedField::new(self.info(), Order::Asc))
    }
}

// 实现 From/Into 用于转换为 FieldInfo
impl<T> From<Field<T>> for FieldInfo {
    fn from(field: Field<T>) -> Self {
        field.info()
    }
}

impl<T> From<&Field<T>> for FieldInfo {
    fn from(field: &Field<T>) -> Self {
        field.info()
    }
}

// 为实现了 IntoValue 的类型提供表达式构建方法
impl<T: IntoValue> Field<T> {
    /// 创建 field = value 表达式
    ///
    /// ```ignore
    /// let expr = User::COLUMNS.id.eq(1);
    /// let result = expr.build();
    /// // result.sql = "\"id\" = $1"
    /// // result.values = [Value::I32(1)]
    /// ```
    pub fn eq(&self, value: T) -> Expression {
        Expression::comparison(self.info(), Operator::Eq, value.into_value())
    }

    /// 创建 field != value 表达式
    pub fn ne(&self, value: T) -> Expression {
        Expression::comparison(self.info(), Operator::Ne, value.into_value())
    }

    /// 创建 field > value 表达式
    pub fn gt(&self, value: T) -> Expression {
        Expression::comparison(self.info(), Operator::Gt, value.into_value())
    }

    /// 创建 field < value 表达式
    pub fn lt(&self, value: T) -> Expression {
        Expression::comparison(self.info(), Operator::Lt, value.into_value())
    }

    /// 创建 field >= value 表达式
    pub fn gte(&self, value: T) -> Expression {
        Expression::comparison(self.info(), Operator::Gte, value.into_value())
    }

    /// 创建 field <= value 表达式
    pub fn lte(&self, value: T) -> Expression {
        Expression::comparison(self.info(), Operator::Lte, value.into_value())
    }

    /// 创建 field BETWEEN low AND high 表达式
    ///
    /// ```ignore
    /// let expr = User::COLUMNS.age.between(18, 65);
    /// let result = expr.build();
    /// // result.sql = "\"age\" BETWEEN $1 AND $2"
    /// // result.values = [Value::I32(18), Value::I32(65)]
    /// ```
    pub fn between(&self, low: T, high: T) -> Expression {
        Expression::comparison_multi(
            self.info(),
            Operator::Between,
            vec![low.into_value(), high.into_value()],
        )
    }

    /// 创建 field IN (values) 表达式
    ///
    /// 当 `values` 为空时生成恒假谓词 `FALSE`（避免 PostgreSQL `IN ()` 语法错误）。
    /// 若希望在参数数量可变时保持单条预编译语句，也可改用 [`Self::eq_any`]。
    ///
    /// ```ignore
    /// let expr = User::COLUMNS.status.in_list(vec![1, 2, 3]);
    /// let result = expr.build();
    /// // result.sql = "\"status\" IN ($1, $2, $3)"
    /// // result.values = [Value::I32(1), Value::I32(2), Value::I32(3)]
    /// ```
    pub fn in_list(&self, values: Vec<T>) -> Expression {
        let values: Vec<Value> = values.into_iter().map(|v| v.into_value()).collect();
        Expression::comparison_multi(self.info(), Operator::In, values)
    }
}

impl<T> Field<T>
where
    Vec<T>: IntoValue,
{
    /// Create a `"field" = ANY($n)` expression binding a PostgreSQL array parameter.
    ///
    /// Unlike [`Self::in_list`], this always binds a single array parameter regardless of slice
    /// length (keeping prepared statement SQL constant for statement caching, and evaluating
    /// cleanly to false for an empty `Vec`).
    pub fn eq_any(&self, values: Vec<T>) -> Expression {
        Expression::comparison(self.info(), Operator::EqAny, values.into_value())
    }
}

// 为 Field<Option<T>> 提供 IS NULL / IS NOT NULL 方法
impl<T: IntoValue> Field<Option<T>> {
    /// 创建 field IS NULL 表达式
    ///
    /// ```ignore
    /// let expr = User::COLUMNS.email.is_null();
    /// let result = expr.build();
    /// // result.sql = "\"email\" IS NULL"
    /// // result.values = []
    /// ```
    pub fn is_null(&self) -> Expression {
        Expression::comparison_no_value(self.info(), Operator::IsNull)
    }

    /// 创建 field IS NOT NULL 表达式
    pub fn is_not_null(&self) -> Expression {
        Expression::comparison_no_value(self.info(), Operator::IsNotNull)
    }
}

impl<T> Field<Option<T>>
where
    Vec<T>: IntoValue,
{
    /// Create a `"field" = ANY($n)` expression on a nullable column matching any non-NULL
    /// element in `values`.
    pub fn eq_any_non_null(&self, values: Vec<T>) -> Expression {
        Expression::comparison(self.info(), Operator::EqAny, values.into_value())
    }
}

/// Escape literal PostgreSQL `LIKE` / `ILIKE` metacharacters (`%`, `_`, and `escape`)
/// by prefixing each occurrence with `escape`.
///
/// Does not wrap the result in `%` wildcards so callers can build prefix (`format!("{}%", ...)`),
/// suffix (`format!("%{}", ...)`), or contains (`format!("%{}%", ...)`) patterns explicitly.
///
/// # Example
/// ```rust
/// use conservator::escape_like_pattern;
///
/// assert_eq!(escape_like_pattern(r"100%_a\b", '\\'), r"100\%\_a\\b");
/// ```
pub fn escape_like_pattern(input: &str, escape: char) -> String {
    let mut out = String::with_capacity(input.len());
    for ch in input.chars() {
        if ch == escape || ch == '%' || ch == '_' {
            out.push(escape);
        }
        out.push(ch);
    }
    out
}

// 为 Field<String> 提供 LIKE / ILIKE 方法
impl Field<String> {
    /// 创建 field LIKE pattern 表达式
    ///
    /// ```ignore
    /// let expr = User::COLUMNS.name.like("John%");
    /// let result = expr.build();
    /// // result.sql = "\"name\" LIKE $1"
    /// // result.values = [Value::new("John%".to_string())]
    /// ```
    pub fn like(&self, pattern: &str) -> Expression {
        Expression::comparison(self.info(), Operator::Like, Value::new(pattern.to_string()))
    }

    /// Create a case-insensitive `"field" ILIKE $1` expression.
    pub fn ilike(&self, pattern: &str) -> Expression {
        Expression::comparison(
            self.info(),
            Operator::ILike,
            Value::new(pattern.to_string()),
        )
    }

    /// Create a case-insensitive `"field" ILIKE $1 ESCAPE $2` expression with an explicit
    /// escape character (pair with [`escape_like_pattern`] to safely match user search terms
    /// containing `%`, `_`, or `escape`).
    pub fn ilike_escaped(&self, pattern: &str, escape: char) -> Expression {
        Expression::comparison_multi(
            self.info(),
            Operator::ILikeEscape,
            vec![
                Value::new(pattern.to_string()),
                Value::new(escape.to_string()),
            ],
        )
    }

    /// Create a case-insensitive substring match (`"field" ILIKE $1 ESCAPE $2`) escaping
    /// `%`, `_`, and `\` inside `needle` automatically.
    pub fn ilike_contains(&self, needle: &str) -> Expression {
        let pattern = format!("%{}%", escape_like_pattern(needle, '\\'));
        self.ilike_escaped(&pattern, '\\')
    }
}

// 为 Field<Option<String>> 提供 LIKE / ILIKE 方法
impl Field<Option<String>> {
    /// Create a `"field" LIKE $1` expression on a nullable text column.
    pub fn like(&self, pattern: &str) -> Expression {
        Expression::comparison(self.info(), Operator::Like, Value::new(pattern.to_string()))
    }

    /// Create a case-insensitive `"field" ILIKE $1` expression on a nullable text column.
    pub fn ilike(&self, pattern: &str) -> Expression {
        Expression::comparison(
            self.info(),
            Operator::ILike,
            Value::new(pattern.to_string()),
        )
    }

    /// Create a case-insensitive `"field" ILIKE $1 ESCAPE $2` expression on a nullable text column.
    pub fn ilike_escaped(&self, pattern: &str, escape: char) -> Expression {
        Expression::comparison_multi(
            self.info(),
            Operator::ILikeEscape,
            vec![
                Value::new(pattern.to_string()),
                Value::new(escape.to_string()),
            ],
        )
    }

    /// Create a case-insensitive substring match on a nullable text column escaping `%`, `_`,
    /// and `\` inside `needle` automatically.
    pub fn ilike_contains(&self, needle: &str) -> Expression {
        let pattern = format!("%{}%", escape_like_pattern(needle, '\\'));
        self.ilike_escaped(&pattern, '\\')
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_field_eq() {
        let field: Field<i32> = Field::new("id", "users", true);
        let expr = field.eq(42);
        let result = expr.build();
        assert_eq!(result.sql, "\"id\" = $1");
        assert_eq!(result.values.len(), 1);
        // Value 内容通过 Debug 验证
        assert!(format!("{:?}", result.values[0]).contains("42"));
    }

    #[test]
    fn test_field_like_and_ilike_escaped() {
        let field: Field<String> = Field::new("name", "users", false);
        let expr = field.like("John%");
        let result = expr.build();
        assert_eq!(result.sql, "\"name\" LIKE $1");
        assert_eq!(result.values.len(), 1);
        assert!(format!("{:?}", result.values[0]).contains("John%"));

        let ilike_res = field.ilike("john%").build();
        assert_eq!(ilike_res.sql, "\"name\" ILIKE $1");
        assert_eq!(ilike_res.values.len(), 1);

        let escaped = field.ilike_escaped(r"%100\%\_%", '\\').build();
        assert_eq!(escaped.sql, "\"name\" ILIKE $1 ESCAPE $2");
        assert_eq!(escaped.values.len(), 2);

        let opt_field: Field<Option<String>> = Field::new("bio", "users", false);
        let opt_res = opt_field.ilike_contains(r"50%_off\now").build();
        assert_eq!(opt_res.sql, "\"bio\" ILIKE $1 ESCAPE $2");
        assert_eq!(opt_res.values.len(), 2);
        assert_eq!(escape_like_pattern(r"50%_off\now", '\\'), r"50\%\_off\\now");
    }

    #[test]
    fn test_field_in_list_and_eq_any() {
        let field: Field<i32> = Field::new("status", "users", false);
        let expr = field.in_list(vec![1, 2, 3]);
        let result = expr.build();
        assert_eq!(result.sql, "\"status\" IN ($1, $2, $3)");
        assert_eq!(result.values.len(), 3);

        let empty_in = field.in_list(vec![]).build();
        assert_eq!(empty_in.sql, "FALSE");
        assert!(empty_in.values.is_empty());

        let any_res = field.eq_any(vec![1, 2, 3]).build();
        assert_eq!(any_res.sql, "\"status\" = ANY($1)");
        assert_eq!(any_res.values.len(), 1);

        let opt_field: Field<Option<i32>> = Field::new("group_id", "users", false);
        let opt_any = opt_field.eq_any_non_null(vec![10, 20]).build();
        assert_eq!(opt_any.sql, "\"group_id\" = ANY($1)");
        assert_eq!(opt_any.values.len(), 1);
    }

    #[test]
    fn test_field_between() {
        let field: Field<i32> = Field::new("age", "users", false);
        let expr = field.between(18, 65);
        let result = expr.build();
        assert_eq!(result.sql, "\"age\" BETWEEN $1 AND $2");
        assert_eq!(result.values.len(), 2);
        assert!(format!("{:?}", result.values[0]).contains("18"));
        assert!(format!("{:?}", result.values[1]).contains("65"));
    }

    #[test]
    fn test_field_is_null() {
        let field: Field<Option<String>> = Field::new("email", "users", false);
        let expr = field.is_null();
        let result = expr.build();
        assert_eq!(result.sql, "\"email\" IS NULL");
        assert!(result.values.is_empty());
    }

    #[test]
    fn test_field_is_not_null() {
        let field: Field<Option<i32>> = Field::new("age", "users", false);
        let expr = field.is_not_null();
        let result = expr.build();
        assert_eq!(result.sql, "\"age\" IS NOT NULL");
        assert!(result.values.is_empty());
    }

    #[test]
    fn test_combined_expression() {
        let id: Field<i32> = Field::new("id", "users", true);
        let name: Field<String> = Field::new("name", "users", false);
        let email: Field<Option<String>> = Field::new("email", "users", false);

        let expr = id.eq(1).and(name.like("John%")).or(email.is_null());
        let result = expr.build();
        assert_eq!(
            result.sql,
            "((\"id\" = $1 AND \"name\" LIKE $2) OR \"email\" IS NULL)"
        );
        assert_eq!(result.values.len(), 2);

        // 验证值的顺序和内容
        assert_eq!(result.values.len(), 2);
        assert!(format!("{:?}", result.values[0]).contains("1"));
        assert!(format!("{:?}", result.values[1]).contains("John%"));
    }

    #[test]
    fn test_field_eq_col_and_aliases() {
        let user_id: Field<i32> = Field::new("id", "users", true);
        let order_user_id: Field<i32> = Field::new("user_id", "orders", false);
        let parent_id: Field<Option<i32>> = Field::new("parent_id", "categories", false);
        let cat_id: Field<i32> = Field::new("id", "categories", true);

        let eq = order_user_id.eq_col(user_id).build();
        assert_eq!(eq.sql, "orders.\"user_id\" = users.\"id\"");
        assert!(eq.values.is_empty());

        // Nullable FK comparing against non-null PK (and vice versa)
        let nullable_left = parent_id.aliased("c").eq_col(cat_id.aliased("p")).build();
        assert_eq!(nullable_left.sql, "\"c\".\"parent_id\" = \"p\".\"id\"");

        let nullable_right = cat_id.aliased("p").eq_col(&parent_id.aliased("c")).build();
        assert_eq!(nullable_right.sql, "\"p\".\"id\" = \"c\".\"parent_id\"");

        // Multi-column ON composition with literal filter
        let order_tenant: Field<i32> = Field::new("tenant_id", "orders", false);
        let user_tenant: Field<i32> = Field::new("tenant_id", "users", false);
        let order_active: Field<bool> = Field::new("active", "orders", false);
        let multi = order_user_id.eq_col(user_id)
            & order_tenant.eq_col(user_tenant)
            & order_active.eq(true);
        let built = multi.build_qualified();
        assert_eq!(
            built.sql,
            "((orders.\"user_id\" = users.\"id\" AND orders.\"tenant_id\" = users.\"tenant_id\") AND orders.\"active\" = $1)"
        );
        assert_eq!(built.values.len(), 1);
    }
}
