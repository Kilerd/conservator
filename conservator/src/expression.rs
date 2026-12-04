//! SQL 表达式系统
//!
//! 提供类型安全的 SQL WHERE 子句构建。

use crate::Error;
use crate::field::Field;
use crate::value::{IntoValue, Value};

/// 字段元信息（不带泛型，用于存储在 Expression 中）
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FieldInfo {
    /// 字段名
    pub name: &'static str,
    /// 表名
    pub table: &'static str,
    /// 是否为主键
    pub is_primary_key: bool,
}

impl FieldInfo {
    /// 创建新的 FieldInfo
    pub const fn new(name: &'static str, table: &'static str, is_primary_key: bool) -> Self {
        Self {
            name,
            table,
            is_primary_key,
        }
    }

    /// 返回带引号的列名
    pub fn quoted_name(&self) -> String {
        format!("\"{}\"", self.name)
    }

    /// 返回带表名前缀的完整列引用
    pub fn qualified_name(&self) -> String {
        format!("{}.\"{}\"", self.table, self.name)
    }
}

/// Parse a PostgreSQL dollar-quote delimiter (`$$` or `$tag$`) starting at `bytes[start] == b'$'`.
/// Returns the byte offset immediately after the closing `$` of the delimiter.
fn parse_dollar_quote_tag(bytes: &[u8], start: usize) -> Option<usize> {
    let len = bytes.len();
    if start + 1 >= len || bytes[start] != b'$' {
        return None;
    }
    if bytes[start + 1] == b'$' {
        return Some(start + 2);
    }
    let first = bytes[start + 1];
    if !(first.is_ascii_alphabetic() || first == b'_' || first >= 0x80) {
        return None;
    }
    let mut i = start + 2;
    while i < len {
        let b = bytes[i];
        if b == b'$' {
            return Some(i + 1);
        }
        if !(b.is_ascii_alphanumeric() || b == b'_' || b >= 0x80) {
            return None;
        }
        i += 1;
    }
    None
}

/// Renumber bound parameter placeholders inside a raw SQL fragment starting at `start_param`.
///
/// Supports either:
/// - Sequential placeholders (`{}` or `$?`), matched 1-to-1 with `value_count`, OR
/// - 1-based positional placeholders (`$1`, `$2`, ...), renumbered to `start_param + (idx - 1)`
///   with every `1..=value_count` referenced at least once (reusing `$N` is allowed).
///
/// SQL string literals (`'...'`, `E'...'`), quoted identifiers (`"..."`), dollar-quoted strings
/// (`$$...$$`, `$tag$...$tag$`), and `$` inside identifiers (`col$1`) are preserved verbatim
/// without placeholder substitution.
///
/// Outside literals, quoted identifiers, and dollar-quoted strings:
/// - Line comments (`--`) and block comments (`/* ... */`, closed or unclosed) are rejected.
/// - Semicolons (`;`) are rejected.
/// - Parentheses must be balanced and parenthesis depth must never become negative.
/// - Unterminated string literals, quoted identifiers, or dollar-quoted strings are rejected.
/// - Placeholders `{}` and `$?` must not immediately follow an identifier character (e.g. `abc{}`).
pub(crate) fn render_raw_sql_template(
    template: &str,
    value_count: usize,
    start_param: usize,
) -> Result<(String, usize), Error> {
    if template.trim().is_empty() {
        return Err(Error::InvalidQuery(
            "raw SQL fragment must not be empty".to_string(),
        ));
    }
    if template.contains('\0') {
        return Err(Error::InvalidQuery(
            "raw SQL fragment must not contain NUL bytes".to_string(),
        ));
    }

    let bytes = template.as_bytes();
    let len = bytes.len();
    let mut out = String::with_capacity(len + value_count * 2);
    let mut seq_count = 0usize;
    let mut saw_positional = false;
    let mut used_positional = vec![false; value_count];
    let mut paren_depth = 0usize;
    let mut i = 0usize;

    while i < len {
        match bytes[i] {
            // Single-quoted string literal ('...'), including E'...' escape strings.
            b'\'' => {
                let is_escape_string = i > 0
                    && matches!(bytes[i - 1], b'e' | b'E')
                    && (i == 1
                        || !(bytes[i - 2].is_ascii_alphanumeric()
                            || bytes[i - 2] == b'_'
                            || bytes[i - 2] >= 0x80));
                let start = i;
                i += 1;
                let mut closed = false;
                while i < len {
                    if is_escape_string && bytes[i] == b'\\' && i + 1 < len {
                        i += 2;
                        continue;
                    }
                    if bytes[i] == b'\'' {
                        i += 1;
                        if i < len && bytes[i] == b'\'' {
                            i += 1;
                            continue;
                        }
                        closed = true;
                        break;
                    }
                    i += 1;
                }
                if !closed {
                    return Err(Error::InvalidQuery(
                        "raw SQL fragment has unterminated single-quoted string literal"
                            .to_string(),
                    ));
                }
                out.push_str(&template[start..i]);
            }
            // Double-quoted identifier ("...").
            b'"' => {
                let start = i;
                i += 1;
                let mut closed = false;
                while i < len {
                    if bytes[i] == b'"' {
                        i += 1;
                        if i < len && bytes[i] == b'"' {
                            i += 1;
                            continue;
                        }
                        closed = true;
                        break;
                    }
                    i += 1;
                }
                if !closed {
                    return Err(Error::InvalidQuery(
                        "raw SQL fragment has unterminated double-quoted identifier".to_string(),
                    ));
                }
                out.push_str(&template[start..i]);
            }
            // Line comments (--) can comment out trailing clauses such as WHERE / closing ')'.
            b'-' if i + 1 < len && bytes[i + 1] == b'-' => {
                return Err(Error::InvalidQuery(
                    "raw SQL fragment must not contain line comments (--)".to_string(),
                ));
            }
            // Block comments (/* ... */, closed or unclosed) are disallowed in raw fragments.
            b'/' if i + 1 < len && bytes[i + 1] == b'*' => {
                return Err(Error::InvalidQuery(
                    "raw SQL fragment must not contain block comments (/* ... */)".to_string(),
                ));
            }
            // Statement-terminating semicolons are disallowed outside literals/dollar-quotes.
            b';' => {
                return Err(Error::InvalidQuery(
                    "raw SQL fragment must not contain semicolons (;)".to_string(),
                ));
            }
            b'(' => {
                paren_depth += 1;
                out.push('(');
                i += 1;
            }
            b')' => {
                if paren_depth == 0 {
                    return Err(Error::InvalidQuery(
                        "raw SQL fragment has unbalanced closing parenthesis ')'".to_string(),
                    ));
                }
                paren_depth -= 1;
                out.push(')');
                i += 1;
            }
            // Sequential placeholder `{}` outside literals/dollar-quotes.
            b'{' if i + 1 < len && bytes[i + 1] == b'}' => {
                let prev_is_ident_char = i > 0
                    && (bytes[i - 1].is_ascii_alphanumeric()
                        || bytes[i - 1] == b'_'
                        || bytes[i - 1] == b'$'
                        || bytes[i - 1] >= 0x80);
                if prev_is_ident_char {
                    return Err(Error::InvalidQuery(
                        "placeholder '{}' must not immediately follow an identifier character"
                            .to_string(),
                    ));
                }
                if saw_positional {
                    return Err(Error::InvalidQuery(
                        "raw SQL fragment cannot mix sequential ({} / $?) and positional ($N) placeholders"
                            .to_string(),
                    ));
                }
                out.push('$');
                out.push_str(&(start_param + seq_count).to_string());
                seq_count += 1;
                i += 2;
            }
            // `$?`, `$1`/`$2`, dollar-quoted string, or `$` inside an identifier.
            b'$' => {
                let prev_is_ident_char = i > 0
                    && (bytes[i - 1].is_ascii_alphanumeric()
                        || bytes[i - 1] == b'_'
                        || bytes[i - 1] == b'$'
                        || bytes[i - 1] >= 0x80);
                if prev_is_ident_char {
                    if i + 1 < len && bytes[i + 1] == b'?' {
                        return Err(Error::InvalidQuery(
                            "placeholder '$?' must not immediately follow an identifier character"
                                .to_string(),
                        ));
                    }
                    out.push('$');
                    i += 1;
                } else if i + 1 < len && bytes[i + 1] == b'?' {
                    if saw_positional {
                        return Err(Error::InvalidQuery(
                            "raw SQL fragment cannot mix sequential ({} / $?) and positional ($N) placeholders"
                                .to_string(),
                        ));
                    }
                    out.push('$');
                    out.push_str(&(start_param + seq_count).to_string());
                    seq_count += 1;
                    i += 2;
                } else if let Some(tag_end) = parse_dollar_quote_tag(bytes, i) {
                    let tag = &bytes[i..tag_end];
                    let start = i;
                    let mut scan = tag_end;
                    let mut found_end = None;
                    while scan + tag.len() <= len {
                        if &bytes[scan..scan + tag.len()] == tag {
                            found_end = Some(scan + tag.len());
                            break;
                        }
                        scan += 1;
                    }
                    if let Some(end) = found_end {
                        out.push_str(&template[start..end]);
                        i = end;
                    } else {
                        return Err(Error::InvalidQuery(
                            "raw SQL fragment has unterminated dollar-quoted string".to_string(),
                        ));
                    }
                } else if i + 1 < len && bytes[i + 1].is_ascii_digit() {
                    if seq_count > 0 {
                        return Err(Error::InvalidQuery(
                            "raw SQL fragment cannot mix sequential ({} / $?) and positional ($N) placeholders"
                                .to_string(),
                        ));
                    }
                    let digit_start = i + 1;
                    let mut digit_end = digit_start;
                    while digit_end < len && bytes[digit_end].is_ascii_digit() {
                        digit_end += 1;
                    }
                    let idx = template[digit_start..digit_end]
                        .parse::<usize>()
                        .map_err(|_| {
                            Error::InvalidQuery(format!(
                                "invalid positional placeholder '${}' in raw SQL fragment",
                                &template[digit_start..digit_end]
                            ))
                        })?;
                    if idx == 0 {
                        return Err(Error::InvalidQuery(
                            "positional placeholder $0 is invalid; PostgreSQL placeholders are 1-based"
                                .to_string(),
                        ));
                    }
                    if idx > value_count {
                        return Err(Error::InvalidQuery(format!(
                            "positional placeholder ${idx} exceeds provided value count ({value_count})"
                        )));
                    }
                    saw_positional = true;
                    used_positional[idx - 1] = true;
                    out.push('$');
                    out.push_str(&(start_param + (idx - 1)).to_string());
                    i = digit_end;
                } else {
                    out.push('$');
                    i += 1;
                }
            }
            _ => {
                let ch = template[i..].chars().next().expect("valid UTF-8 boundary");
                out.push(ch);
                i += ch.len_utf8();
            }
        }
    }

    if paren_depth != 0 {
        return Err(Error::InvalidQuery(
            "raw SQL fragment has unclosed parenthesis '('".to_string(),
        ));
    }

    if saw_positional {
        if let Some(unused_idx) = used_positional.iter().position(|used| !*used) {
            return Err(Error::InvalidQuery(format!(
                "raw SQL fragment provided {value_count} value(s), but positional placeholder ${} is unused",
                unused_idx + 1
            )));
        }
    } else if seq_count != value_count {
        return Err(Error::InvalidQuery(format!(
            "raw SQL fragment has {seq_count} placeholder(s), but {value_count} value(s) were provided"
        )));
    }

    Ok((out, start_param + value_count))
}

/// SQL 操作符
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum Operator {
    /// =
    Eq,
    /// !=
    Ne,
    /// >
    Gt,
    /// <
    Lt,
    /// >=
    Gte,
    /// <=
    Lte,
    /// LIKE
    Like,
    /// ILIKE (case-insensitive pattern match)
    ILike,
    /// ILIKE ... ESCAPE ...
    ILikeEscape,
    /// IN
    In,
    /// = ANY($n)
    EqAny,
    /// IS NULL
    IsNull,
    /// IS NOT NULL
    IsNotNull,
    /// BETWEEN
    Between,
}

impl Operator {
    /// 返回操作符的 SQL 表示
    pub fn to_sql(self) -> &'static str {
        match self {
            Operator::Eq => "=",
            Operator::Ne => "!=",
            Operator::Gt => ">",
            Operator::Lt => "<",
            Operator::Gte => ">=",
            Operator::Lte => "<=",
            Operator::Like => "LIKE",
            Operator::ILike | Operator::ILikeEscape => "ILIKE",
            Operator::In => "IN",
            Operator::EqAny => "= ANY",
            Operator::IsNull => "IS NULL",
            Operator::IsNotNull => "IS NOT NULL",
            Operator::Between => "BETWEEN",
        }
    }
}

/// SQL 表达式
///
/// 包含 SQL 片段和绑定的参数值
#[derive(Debug)]
#[non_exhaustive]
pub enum Expression {
    /// 比较表达式: field op value
    Comparison {
        /// 字段元信息
        field: FieldInfo,
        /// 操作符
        operator: Operator,
        /// 绑定的参数值
        values: Vec<Value>,
    },
    /// 行值元组比较表达式: ("col1", "col2") < ($1, $2)
    TupleComparison {
        /// 参与比较的字段列表
        fields: Vec<FieldInfo>,
        /// 比较操作符 (=, !=, <, <=, >, >=)
        operator: Operator,
        /// 绑定的参数值（与 fields 一一对应）
        values: Vec<Value>,
    },
    /// 参数化原始 SQL 条件片段（静态模板，占位符 `{}` / `$?` 或 `$1..$N` 会自动按查询偏移重编号）
    Raw {
        /// 静态原始 SQL 模板
        sql: &'static str,
        /// 绑定的参数值
        values: Vec<Value>,
    },
    /// AND 组合表达式
    And(Box<Expression>, Box<Expression>),
    /// OR 组合表达式
    Or(Box<Expression>, Box<Expression>),
}

/// 表达式生成的 SQL 结果
#[derive(Debug)]
pub struct SqlResult {
    /// SQL 字符串（带 $1, $2 等占位符）
    pub sql: String,
    /// 绑定的参数值（按顺序）
    pub values: Vec<Value>,
}

impl Expression {
    /// 创建一个带单个值的比较表达式
    pub fn comparison(field: FieldInfo, operator: Operator, value: Value) -> Self {
        Expression::Comparison {
            field,
            operator,
            values: vec![value],
        }
    }

    /// 创建一个无值的比较表达式（用于 IS NULL 等）
    pub fn comparison_no_value(field: FieldInfo, operator: Operator) -> Self {
        Expression::Comparison {
            field,
            operator,
            values: vec![],
        }
    }

    /// 创建一个带多个值的比较表达式（用于 IN, BETWEEN, ILIKE ESCAPE）
    pub fn comparison_multi(field: FieldInfo, operator: Operator, values: Vec<Value>) -> Self {
        Expression::Comparison {
            field,
            operator,
            values,
        }
    }

    /// Create a raw SQL predicate fragment with automatically renumbered bound parameters.
    ///
    /// Useful for PostgreSQL expressions such as `EXISTS (...)` subqueries or JSONB predicates
    /// (`"spec"->>'archived' IS DISTINCT FROM {}`) inside a dynamic [`crate::SelectBuilder`],
    /// [`crate::UpdateBuilder`], or [`crate::DeleteBuilder`].
    ///
    /// Supported placeholder styles (outside SQL string literals, quoted identifiers, and
    /// dollar-quoted strings):
    /// - Sequential: `{}` or `$?` (must match `values.len()` 1-to-1; must not immediately follow
    ///   an identifier character such as `abc{}`).
    /// - Positional (1-based): `$1`, `$2`, ... (renumbered to the enclosing query's parameter
    ///   offset; the same `$N` may be referenced multiple times, and every `1..=values.len()`
    ///   must be used).
    ///
    /// The rendered SQL is wrapped in parentheses `(...)` so `AND`/`OR` precedence with
    /// surrounding filters is always preserved. Line comments (`--`), block comments (`/* ... */`),
    /// semicolons (`;`), unbalanced parentheses, unterminated string/identifier/dollar-quote
    /// literals, placeholder mismatches, `$0`, mixing sequential and positional placeholders,
    /// empty templates, or NUL bytes return [`Error::InvalidQuery`] from [`Self::try_build`] and
    /// query execution methods.
    ///
    /// # Security
    ///
    /// `sql` is restricted to `&'static str` so untrusted runtime strings cannot be formatted into
    /// SQL. For dynamic keys (such as a dynamic JSONB key), bind the key as a parameter instead:
    /// `Expression::raw("\"spec\"->>{} = {}", vec![key.into_value(), val.into_value()])`.
    pub fn raw(sql: &'static str, values: Vec<Value>) -> Self {
        Expression::Raw { sql, values }
    }

    /// 获取表达式中涉及的所有字段信息
    pub fn fields(&self) -> Vec<FieldInfo> {
        match self {
            Expression::Comparison { field, .. } => vec![*field],
            Expression::TupleComparison { fields, .. } => fields.clone(),
            Expression::Raw { .. } => Vec::new(),
            Expression::And(left, right) | Expression::Or(left, right) => {
                let mut fields = left.fields();
                fields.extend(right.fields());
                fields
            }
        }
    }

    /// 用 AND 组合两个表达式
    pub fn and(self, other: Expression) -> Expression {
        Expression::And(Box::new(self), Box::new(other))
    }

    /// 用 OR 组合两个表达式
    pub fn or(self, other: Expression) -> Expression {
        Expression::Or(Box::new(self), Box::new(other))
    }

    /// Validate and generate the SQL result (checking any [`Expression::Raw`] placeholders).
    pub fn try_build(self) -> Result<SqlResult, Error> {
        let (sql, values, _) = self.try_build_internal_with_qualifier(1, false)?;
        Ok(SqlResult { sql, values })
    }

    /// Validate and build SQL starting at `start_param`, returning `(sql, values, next_param)`.
    pub fn try_build_with_offset(
        self,
        start_param: usize,
    ) -> Result<(String, Vec<Value>, usize), Error> {
        self.try_build_internal_with_qualifier(start_param, false)
    }

    /// Validate and generate table-qualified SQL (`table."column"`) for JOIN contexts.
    pub fn try_build_qualified(self) -> Result<SqlResult, Error> {
        let (sql, values, _) = self.try_build_internal_with_qualifier(1, true)?;
        Ok(SqlResult { sql, values })
    }

    /// 生成完整的 SQL 结果
    ///
    /// 返回包含 SQL 字符串和参数值的 SqlResult。
    ///
    /// # Panics
    ///
    /// Panics if the expression contains an invalid [`Expression::Raw`] template (for example
    /// placeholder mismatch, comments, or unbalanced parentheses). Use [`Self::try_build`] to
    /// handle validation errors without panicking.
    pub fn build(self) -> SqlResult {
        let (sql, values, _) = self.build_internal(1);
        SqlResult { sql, values }
    }

    /// 从指定的参数索引开始构建 SQL
    ///
    /// 返回 (sql, values, next_param_index)
    /// 用于在更大的查询中嵌入表达式。
    ///
    /// # Panics
    ///
    /// Panics if the expression contains an invalid [`Expression::Raw`] template. Use
    /// [`Self::try_build_with_offset`] to receive [`Error::InvalidQuery`] instead.
    pub fn build_with_offset(self, start_param: usize) -> (String, Vec<Value>, usize) {
        self.build_internal(start_param)
    }

    /// 内部构建方法（使用带引号的字段名）
    ///
    /// 返回 (sql, values, next_param_index)
    fn build_internal(self, start_param: usize) -> (String, Vec<Value>, usize) {
        self.build_internal_with_qualifier(start_param, false)
    }

    /// Checked internal builder supporting `Expression::Raw` validation.
    pub(crate) fn try_build_internal_with_qualifier(
        self,
        start_param: usize,
        use_qualified: bool,
    ) -> Result<(String, Vec<Value>, usize), Error> {
        match self {
            Expression::Comparison {
                field,
                operator,
                values,
            } => Ok(build_comparison(
                field,
                operator,
                values,
                start_param,
                use_qualified,
            )),
            Expression::TupleComparison {
                fields,
                operator,
                values,
            } => Ok(build_tuple_comparison(
                fields,
                operator,
                values,
                start_param,
                use_qualified,
            )),
            Expression::Raw { sql, values } => {
                let (rendered, next_param) =
                    render_raw_sql_template(sql, values.len(), start_param)?;
                Ok((format!("({})", rendered), values, next_param))
            }
            Expression::And(left, right) => {
                let (left_sql, mut left_values, next_param) =
                    left.try_build_internal_with_qualifier(start_param, use_qualified)?;
                let (right_sql, right_values, next_param) =
                    right.try_build_internal_with_qualifier(next_param, use_qualified)?;
                left_values.extend(right_values);
                Ok((
                    format!("({} AND {})", left_sql, right_sql),
                    left_values,
                    next_param,
                ))
            }
            Expression::Or(left, right) => {
                let (left_sql, mut left_values, next_param) =
                    left.try_build_internal_with_qualifier(start_param, use_qualified)?;
                let (right_sql, right_values, next_param) =
                    right.try_build_internal_with_qualifier(next_param, use_qualified)?;
                left_values.extend(right_values);
                Ok((
                    format!("({} OR {})", left_sql, right_sql),
                    left_values,
                    next_param,
                ))
            }
        }
    }

    /// 内部构建方法
    ///
    /// `use_qualified` 为 true 时使用 table."column" 格式
    fn build_internal_with_qualifier(
        self,
        start_param: usize,
        use_qualified: bool,
    ) -> (String, Vec<Value>, usize) {
        match self {
            Expression::Comparison {
                field,
                operator,
                values,
            } => build_comparison(field, operator, values, start_param, use_qualified),
            Expression::TupleComparison {
                fields,
                operator,
                values,
            } => build_tuple_comparison(fields, operator, values, start_param, use_qualified),
            Expression::Raw { sql, values } => {
                let (rendered, next_param) =
                    render_raw_sql_template(sql, values.len(), start_param).unwrap_or_else(|err| {
                        panic!(
                            "invalid raw SQL template in Expression::build(): {err}; \
                             use try_build() to handle errors without panicking"
                        )
                    });
                (format!("({})", rendered), values, next_param)
            }
            Expression::And(left, right) => {
                let (left_sql, mut left_values, next_param) =
                    left.build_internal_with_qualifier(start_param, use_qualified);
                let (right_sql, right_values, next_param) =
                    right.build_internal_with_qualifier(next_param, use_qualified);
                left_values.extend(right_values);
                (
                    format!("({} AND {})", left_sql, right_sql),
                    left_values,
                    next_param,
                )
            }
            Expression::Or(left, right) => {
                let (left_sql, mut left_values, next_param) =
                    left.build_internal_with_qualifier(start_param, use_qualified);
                let (right_sql, right_values, next_param) =
                    right.build_internal_with_qualifier(next_param, use_qualified);
                left_values.extend(right_values);
                (
                    format!("({} OR {})", left_sql, right_sql),
                    left_values,
                    next_param,
                )
            }
        }
    }

    /// 生成带表名前缀的 SQL（用于 JOIN 场景）
    ///
    /// 返回包含 SQL 字符串和参数值的 SqlResult。
    ///
    /// # Panics
    ///
    /// Panics if the expression contains an invalid [`Expression::Raw`] template. Use
    /// [`Self::try_build_qualified`] to receive [`Error::InvalidQuery`] instead.
    pub fn build_qualified(self) -> SqlResult {
        let (sql, values, _) = self.build_internal_with_qualifier(1, true);
        SqlResult { sql, values }
    }
}

fn build_comparison(
    field: FieldInfo,
    operator: Operator,
    values: Vec<Value>,
    start_param: usize,
    use_qualified: bool,
) -> (String, Vec<Value>, usize) {
    let field_name = if use_qualified {
        field.qualified_name()
    } else {
        field.quoted_name()
    };
    let param_count = values.len();
    let sql = match operator {
        Operator::IsNull | Operator::IsNotNull => {
            format!("{} {}", field_name, operator.to_sql())
        }
        Operator::In => {
            if param_count == 0 {
                // Empty `IN ()` is a SQL syntax error in PostgreSQL; membership in an
                // empty set is always false.
                "FALSE".to_string()
            } else {
                let params: Vec<String> = (0..param_count)
                    .map(|i| format!("${}", start_param + i))
                    .collect();
                format!("{} IN ({})", field_name, params.join(", "))
            }
        }
        Operator::EqAny => format!("{} = ANY(${})", field_name, start_param),
        Operator::ILikeEscape => format!(
            "{} ILIKE ${} ESCAPE ${}",
            field_name,
            start_param,
            start_param + 1
        ),
        Operator::Between => {
            format!(
                "{} BETWEEN ${} AND ${}",
                field_name,
                start_param,
                start_param + 1
            )
        }
        _ => {
            format!("{} {} ${}", field_name, operator.to_sql(), start_param)
        }
    };
    (sql, values, start_param + param_count)
}

fn build_tuple_comparison(
    fields: Vec<FieldInfo>,
    operator: Operator,
    values: Vec<Value>,
    start_param: usize,
    use_qualified: bool,
) -> (String, Vec<Value>, usize) {
    let col_list = fields
        .iter()
        .map(|f| {
            if use_qualified {
                f.qualified_name()
            } else {
                f.quoted_name()
            }
        })
        .collect::<Vec<_>>()
        .join(", ");
    let param_count = values.len();
    let param_list = (0..param_count)
        .map(|i| format!("${}", start_param + i))
        .collect::<Vec<_>>()
        .join(", ");
    let sql = format!("({}) {} ({})", col_list, operator.to_sql(), param_list);
    (sql, values, start_param + param_count)
}

/// Two-column row-value tuple helper for PostgreSQL composite cursor comparisons
/// such as `("updated_at", "id") < ($1, $2)`.
///
/// Construct via [`tuple2`].
#[derive(Debug, Clone, Copy)]
pub struct Tuple2<A, B> {
    first: Field<A>,
    second: Field<B>,
}

/// Construct a 2-column row-value tuple for index-friendly keyset cursor comparisons.
///
/// # Example
/// ```ignore
/// use conservator::tuple2;
///
/// let cursor = tuple2(Item::COLUMNS.updated_at, Item::COLUMNS.id)
///     .lt((last_updated_at, last_id));
/// // SQL: ("updated_at", "id") < ($1, $2)
/// ```
pub const fn tuple2<A, B>(first: Field<A>, second: Field<B>) -> Tuple2<A, B> {
    Tuple2 { first, second }
}

impl<A: IntoValue, B: IntoValue> Tuple2<A, B> {
    fn compare(&self, operator: Operator, values: (A, B)) -> Expression {
        Expression::TupleComparison {
            fields: vec![self.first.info(), self.second.info()],
            operator,
            values: vec![values.0.into_value(), values.1.into_value()],
        }
    }

    /// Create `("a", "b") = ($1, $2)`.
    pub fn eq(&self, values: (A, B)) -> Expression {
        self.compare(Operator::Eq, values)
    }

    /// Create `("a", "b") != ($1, $2)`.
    pub fn ne(&self, values: (A, B)) -> Expression {
        self.compare(Operator::Ne, values)
    }

    /// Create `("a", "b") < ($1, $2)` (commonly used for `ORDER BY a DESC, b DESC` keyset cursors).
    pub fn lt(&self, values: (A, B)) -> Expression {
        self.compare(Operator::Lt, values)
    }

    /// Create `("a", "b") <= ($1, $2)`.
    pub fn lte(&self, values: (A, B)) -> Expression {
        self.compare(Operator::Lte, values)
    }

    /// Create `("a", "b") > ($1, $2)` (commonly used for `ORDER BY a ASC, b ASC` keyset cursors).
    pub fn gt(&self, values: (A, B)) -> Expression {
        self.compare(Operator::Gt, values)
    }

    /// Create `("a", "b") >= ($1, $2)`.
    pub fn gte(&self, values: (A, B)) -> Expression {
        self.compare(Operator::Gte, values)
    }
}

/// Three-column row-value tuple helper for PostgreSQL composite cursor comparisons
/// such as `("priority", "updated_at", "id") < ($1, $2, $3)`.
///
/// Construct via [`tuple3`].
#[derive(Debug, Clone, Copy)]
pub struct Tuple3<A, B, C> {
    first: Field<A>,
    second: Field<B>,
    third: Field<C>,
}

/// Construct a 3-column row-value tuple for composite keyset cursor comparisons.
pub const fn tuple3<A, B, C>(
    first: Field<A>,
    second: Field<B>,
    third: Field<C>,
) -> Tuple3<A, B, C> {
    Tuple3 {
        first,
        second,
        third,
    }
}

impl<A: IntoValue, B: IntoValue, C: IntoValue> Tuple3<A, B, C> {
    fn compare(&self, operator: Operator, values: (A, B, C)) -> Expression {
        Expression::TupleComparison {
            fields: vec![self.first.info(), self.second.info(), self.third.info()],
            operator,
            values: vec![
                values.0.into_value(),
                values.1.into_value(),
                values.2.into_value(),
            ],
        }
    }

    /// Create `("a", "b", "c") = ($1, $2, $3)`.
    pub fn eq(&self, values: (A, B, C)) -> Expression {
        self.compare(Operator::Eq, values)
    }

    /// Create `("a", "b", "c") != ($1, $2, $3)`.
    pub fn ne(&self, values: (A, B, C)) -> Expression {
        self.compare(Operator::Ne, values)
    }

    /// Create `("a", "b", "c") < ($1, $2, $3)`.
    pub fn lt(&self, values: (A, B, C)) -> Expression {
        self.compare(Operator::Lt, values)
    }

    /// Create `("a", "b", "c") <= ($1, $2, $3)`.
    pub fn lte(&self, values: (A, B, C)) -> Expression {
        self.compare(Operator::Lte, values)
    }

    /// Create `("a", "b", "c") > ($1, $2, $3)`.
    pub fn gt(&self, values: (A, B, C)) -> Expression {
        self.compare(Operator::Gt, values)
    }

    /// Create `("a", "b", "c") >= ($1, $2, $3)`.
    pub fn gte(&self, values: (A, B, C)) -> Expression {
        self.compare(Operator::Gte, values)
    }
}

// 实现 & 运算符，等价于 and()
impl std::ops::BitAnd for Expression {
    type Output = Expression;

    /// 使用 `&` 运算符组合两个表达式（AND）
    ///
    /// ```ignore
    /// let expr = id.eq(1) & name.like("John%");
    /// // 等价于 id.eq(1).and(name.like("John%"))
    /// ```
    fn bitand(self, rhs: Self) -> Self::Output {
        self.and(rhs)
    }
}

// 实现 | 运算符，等价于 or()
impl std::ops::BitOr for Expression {
    type Output = Expression;

    /// 使用 `|` 运算符组合两个表达式（OR）
    ///
    /// ```ignore
    /// let expr = id.eq(1) | email.is_null();
    /// // 等价于 id.eq(1).or(email.is_null())
    /// ```
    fn bitor(self, rhs: Self) -> Self::Output {
        self.or(rhs)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn id_field() -> FieldInfo {
        FieldInfo::new("id", "users", true)
    }

    fn name_field() -> FieldInfo {
        FieldInfo::new("name", "users", false)
    }

    fn email_field() -> FieldInfo {
        FieldInfo::new("email", "users", false)
    }

    #[test]
    fn test_field_info() {
        let field = id_field();
        assert_eq!(field.quoted_name(), "\"id\"");
        assert_eq!(field.qualified_name(), "users.\"id\"");
    }

    #[test]
    fn test_operator_to_sql() {
        assert_eq!(Operator::Eq.to_sql(), "=");
        assert_eq!(Operator::Ne.to_sql(), "!=");
        assert_eq!(Operator::Like.to_sql(), "LIKE");
        assert_eq!(Operator::ILike.to_sql(), "ILIKE");
        assert_eq!(Operator::ILikeEscape.to_sql(), "ILIKE");
        assert_eq!(Operator::EqAny.to_sql(), "= ANY");
        assert_eq!(Operator::IsNull.to_sql(), "IS NULL");
    }

    #[test]
    fn test_simple_comparison() {
        let expr = Expression::comparison(id_field(), Operator::Eq, Value::new(42));
        let result = expr.build();
        assert_eq!(result.sql, "\"id\" = $1");
        assert_eq!(result.values.len(), 1);
        assert!(format!("{:?}", result.values[0]).contains("42"));
    }

    #[test]
    fn test_like_with_value() {
        let expr = Expression::comparison(
            name_field(),
            Operator::Like,
            Value::new("John%".to_string()),
        );
        let result = expr.build();
        assert_eq!(result.sql, "\"name\" LIKE $1");
        assert_eq!(result.values.len(), 1);
        assert!(format!("{:?}", result.values[0]).contains("John%"));
    }

    #[test]
    fn test_is_null() {
        let expr = Expression::comparison_no_value(email_field(), Operator::IsNull);
        let result = expr.build();
        assert_eq!(result.sql, "\"email\" IS NULL");
        assert!(result.values.is_empty());
    }

    #[test]
    fn test_between() {
        let age_field = FieldInfo::new("age", "users", false);
        let expr = Expression::comparison_multi(
            age_field,
            Operator::Between,
            vec![Value::new(18), Value::new(65)],
        );
        let result = expr.build();
        assert_eq!(result.sql, "\"age\" BETWEEN $1 AND $2");
        assert_eq!(result.values.len(), 2);
    }

    #[test]
    fn test_in_and_empty_in() {
        let status_field = FieldInfo::new("status", "users", false);
        let expr = Expression::comparison_multi(
            status_field,
            Operator::In,
            vec![Value::new(1), Value::new(2), Value::new(3)],
        );
        let result = expr.build();
        assert_eq!(result.sql, "\"status\" IN ($1, $2, $3)");
        assert_eq!(result.values.len(), 3);

        let empty = Expression::comparison_multi(status_field, Operator::In, vec![]);
        let combined = Expression::comparison(id_field(), Operator::Eq, Value::new(7)) & empty;
        let combined_res = combined.build();
        assert_eq!(combined_res.sql, "(\"id\" = $1 AND FALSE)");
        assert_eq!(combined_res.values.len(), 1);
    }

    #[test]
    fn test_raw_expression_renumbering_literals_and_validation() {
        // Sequential `{}` with JSONB `'{}'::jsonb` literal preserved
        let raw_jsonb = Expression::raw(
            "\"spec\" @> '{}'::jsonb AND \"spec\"->>'flag' IS DISTINCT FROM {}",
            vec!["true".to_string().into_value()],
        );
        let combined = Expression::comparison(id_field(), Operator::Eq, Value::new(10)) & raw_jsonb;
        let res = combined.try_build().unwrap();
        assert_eq!(
            res.sql,
            "(\"id\" = $1 AND (\"spec\" @> '{}'::jsonb AND \"spec\"->>'flag' IS DISTINCT FROM $2))"
        );
        assert_eq!(res.values.len(), 2);

        // Positional `$1`/`$2` with reuse, identifier `$`, and comments/parens/semicolons
        // safely ignored inside single-quoted literals and dollar-quoted strings.
        let raw_pos = Expression::raw(
            "col$1 = $1 OR EXISTS (SELECT 1 FROM t WHERE k = $1 AND v = $2 AND note = '-- /* ) ;' AND tag = $$-- /* ( ; $4 $$)",
            vec!["a".to_string().into_value(), 99i32.into_value()],
        );
        let (sql, vals, next) = raw_pos.try_build_with_offset(5).unwrap();
        assert_eq!(
            sql,
            "(col$1 = $5 OR EXISTS (SELECT 1 FROM t WHERE k = $5 AND v = $6 AND note = '-- /* ) ;' AND tag = $$-- /* ( ; $4 $$))"
        );
        assert_eq!(vals.len(), 2);
        assert_eq!(next, 7);

        // Sequential `$?` placeholders
        let raw_seq = Expression::raw(
            "\"a\" = $? AND \"b\" = $?",
            vec![1i32.into_value(), 2i32.into_value()],
        );
        let (sql_seq, vals_seq, next_seq) = raw_seq.try_build_with_offset(3).unwrap();
        assert_eq!(sql_seq, "(\"a\" = $3 AND \"b\" = $4)");
        assert_eq!(vals_seq.len(), 2);
        assert_eq!(next_seq, 5);

        // Validation failures: empty, NUL, placeholder count/style errors
        assert!(matches!(
            Expression::raw("   ", vec![]).try_build(),
            Err(Error::InvalidQuery(_))
        ));
        assert!(matches!(
            Expression::raw("a = {}\0", vec![1i32.into_value()]).try_build(),
            Err(Error::InvalidQuery(_))
        ));
        assert!(matches!(
            Expression::raw("a = {} AND b = {}", vec![1i32.into_value()]).try_build(),
            Err(Error::InvalidQuery(_))
        ));
        assert!(matches!(
            Expression::raw(
                "a = $1 AND b = {}",
                vec![1i32.into_value(), 2i32.into_value()]
            )
            .try_build(),
            Err(Error::InvalidQuery(_))
        ));
        assert!(matches!(
            Expression::raw("a = $0", vec![1i32.into_value()]).try_build(),
            Err(Error::InvalidQuery(_))
        ));
        assert!(matches!(
            Expression::raw("a = $2", vec![1i32.into_value()]).try_build(),
            Err(Error::InvalidQuery(_))
        ));
        assert!(matches!(
            Expression::raw("a = $1", vec![1i32.into_value(), 2i32.into_value()]).try_build(),
            Err(Error::InvalidQuery(_))
        ));

        // Security validation failures: comments, unbalanced parens, semicolons, adjacent ident,
        // unterminated literals
        assert!(matches!(
            Expression::raw("x = {}) OR (true", vec![1i32.into_value()]).try_build(),
            Err(Error::InvalidQuery(_))
        ));
        assert!(matches!(
            Expression::raw("(x = 1", vec![]).try_build(),
            Err(Error::InvalidQuery(_))
        ));
        assert!(matches!(
            Expression::raw("x = 1 -- comment", vec![]).try_build(),
            Err(Error::InvalidQuery(_))
        ));
        assert!(matches!(
            Expression::raw("x = 1 /* closed */", vec![]).try_build(),
            Err(Error::InvalidQuery(_))
        ));
        assert!(matches!(
            Expression::raw("x = 1 /* unclosed", vec![]).try_build(),
            Err(Error::InvalidQuery(_))
        ));
        assert!(matches!(
            Expression::raw("x = 1; DROP TABLE users", vec![]).try_build(),
            Err(Error::InvalidQuery(_))
        ));
        assert!(matches!(
            Expression::raw("abc{}", vec![1i32.into_value()]).try_build(),
            Err(Error::InvalidQuery(_))
        ));
        assert!(matches!(
            Expression::raw("abc$?", vec![1i32.into_value()]).try_build(),
            Err(Error::InvalidQuery(_))
        ));
        assert!(matches!(
            Expression::raw("x = 'unterminated", vec![]).try_build(),
            Err(Error::InvalidQuery(_))
        ));
        assert!(matches!(
            Expression::raw("x = $$unterminated", vec![]).try_build(),
            Err(Error::InvalidQuery(_))
        ));
    }

    #[test]
    #[should_panic(expected = "invalid raw SQL template")]
    fn test_expression_build_panics_on_invalid_raw_template() {
        let _ = Expression::raw("a = $1 AND b = $2", vec![1i32.into_value()]).build();
    }

    #[test]
    fn test_tuple2_and_tuple3_cursor_comparisons() {
        let f_ts: Field<i64> = Field::new("updated_at", "items", false);
        let f_id: Field<i32> = Field::new("id", "items", true);
        let f_prio: Field<i32> = Field::new("priority", "items", false);

        let expr2 = tuple2(f_ts, f_id).lt((1000i64, 42i32));
        assert_eq!(expr2.fields().len(), 2);
        let (sql2, vals2, next2) = expr2.try_build_with_offset(3).unwrap();
        assert_eq!(sql2, "(\"updated_at\", \"id\") < ($3, $4)");
        assert_eq!(vals2.len(), 2);
        assert_eq!(next2, 5);

        let expr2_qual = tuple2(f_ts, f_id).gt((1000i64, 42i32)).build_qualified();
        assert_eq!(
            expr2_qual.sql,
            "(items.\"updated_at\", items.\"id\") > ($1, $2)"
        );

        let expr3 = tuple3(f_prio, f_ts, f_id).lte((1i32, 2000i64, 7i32));
        let res3 = expr3.try_build().unwrap();
        assert_eq!(
            res3.sql,
            "(\"priority\", \"updated_at\", \"id\") <= ($1, $2, $3)"
        );
        assert_eq!(res3.values.len(), 3);
    }

    #[test]
    fn test_and_expression() {
        let left = Expression::comparison(id_field(), Operator::Eq, Value::new(1));
        let right = Expression::comparison(
            name_field(),
            Operator::Like,
            Value::new("John%".to_string()),
        );
        let expr = left.and(right);
        let result = expr.build();
        assert_eq!(result.sql, "(\"id\" = $1 AND \"name\" LIKE $2)");
        assert_eq!(result.values.len(), 2);
    }

    #[test]
    fn test_complex_expression() {
        let id_eq = Expression::comparison(id_field(), Operator::Eq, Value::new(1));
        let name_like = Expression::comparison(
            name_field(),
            Operator::Like,
            Value::new("John%".to_string()),
        );
        let email_null = Expression::comparison_no_value(email_field(), Operator::IsNull);

        let expr = id_eq.and(name_like).or(email_null);
        let result = expr.build();
        assert_eq!(
            result.sql,
            "((\"id\" = $1 AND \"name\" LIKE $2) OR \"email\" IS NULL)"
        );
        assert_eq!(result.values.len(), 2);
    }

    #[test]
    fn test_build_qualified() {
        let expr = Expression::comparison(id_field(), Operator::Eq, Value::new(1));
        let result = expr.build_qualified();
        assert_eq!(result.sql, "users.\"id\" = $1");
    }

    #[test]
    fn test_get_fields() {
        let id_eq = Expression::comparison(id_field(), Operator::Eq, Value::new(1));
        let name_like = Expression::comparison(
            name_field(),
            Operator::Like,
            Value::new("John%".to_string()),
        );
        let expr = id_eq.and(name_like);
        let fields = expr.fields();
        assert_eq!(fields.len(), 2);
        assert_eq!(fields[0].name, "id");
        assert_eq!(fields[1].name, "name");
    }

    #[test]
    fn test_bitand_operator() {
        let id_eq = Expression::comparison(id_field(), Operator::Eq, Value::new(1));
        let name_like = Expression::comparison(
            name_field(),
            Operator::Like,
            Value::new("John%".to_string()),
        );
        // 使用 & 运算符
        let expr = id_eq & name_like;
        let result = expr.build();
        assert_eq!(result.sql, "(\"id\" = $1 AND \"name\" LIKE $2)");
    }

    #[test]
    fn test_bitor_operator() {
        let id_eq = Expression::comparison(id_field(), Operator::Eq, Value::new(1));
        let email_null = Expression::comparison_no_value(email_field(), Operator::IsNull);
        // 使用 | 运算符
        let expr = id_eq | email_null;
        let result = expr.build();
        assert_eq!(result.sql, "(\"id\" = $1 OR \"email\" IS NULL)");
    }

    #[test]
    fn test_combined_operators() {
        let id_eq = Expression::comparison(id_field(), Operator::Eq, Value::new(1));
        let name_like = Expression::comparison(
            name_field(),
            Operator::Like,
            Value::new("John%".to_string()),
        );
        let email_null = Expression::comparison_no_value(email_field(), Operator::IsNull);
        // 使用 & 和 | 运算符组合
        let expr = (id_eq & name_like) | email_null;
        let result = expr.build();
        assert_eq!(
            result.sql,
            "((\"id\" = $1 AND \"name\" LIKE $2) OR \"email\" IS NULL)"
        );
    }
}
