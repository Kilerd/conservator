//! SQL 参数值类型
//!
//! 提供类型擦除的 `Value` 和 `IntoValue` trait，支持任意实现 `ToSql` 的类型。

use std::error::Error;
use std::fmt::Debug;
use tokio_postgres::types::{FromSql, IsNull, ToSql, Type, private::BytesMut, to_sql_checked};
use uuid::Uuid;

// ============================================================================
// SqlType trait - 用于自定义类型扩展
// ============================================================================

/// 自定义 SQL 类型 trait
///
/// 实现此 trait 来支持自定义 PostgreSQL 类型。
/// 使用 `SqlTypeWrapper<T>` 包装器来获得 `ToSql` 和 `FromSql` 实现。
pub trait SqlType: Sized + Send + Sync + Debug {
    /// 将值序列化为 SQL 参数
    fn to_sql_value(
        &self,
        ty: &Type,
        out: &mut BytesMut,
    ) -> Result<IsNull, Box<dyn Error + Sync + Send>>;

    /// 从数据库结果解析值
    fn from_sql_value(ty: &Type, raw: &[u8]) -> Result<Self, Box<dyn Error + Sync + Send>>;

    /// 从 NULL 值解析（默认返回错误，Option 类型重写此方法）
    fn from_sql_null_value(_ty: &Type) -> Result<Self, Box<dyn Error + Sync + Send>> {
        Err("unexpected NULL value".into())
    }

    /// 检查是否接受此 PostgreSQL 类型
    fn accepts(ty: &Type) -> bool;
}

// ============================================================================
// SqlTypeWrapper - 桥接 SqlType 到 ToSql/FromSql
// ============================================================================

/// SQL 类型包装器，将 `SqlType` 转换为 `ToSql`/`FromSql`
#[derive(Debug, Clone)]
pub struct SqlTypeWrapper<T>(pub T);

impl<T> SqlTypeWrapper<T> {
    pub fn new(value: T) -> Self {
        SqlTypeWrapper(value)
    }

    pub fn into_inner(self) -> T {
        self.0
    }
}

impl<T: SqlType> ToSql for SqlTypeWrapper<T> {
    fn to_sql(
        &self,
        ty: &Type,
        out: &mut BytesMut,
    ) -> Result<IsNull, Box<dyn Error + Sync + Send>> {
        self.0.to_sql_value(ty, out)
    }

    fn accepts(ty: &Type) -> bool {
        T::accepts(ty)
    }

    to_sql_checked!();
}

impl<'a, T: SqlType> FromSql<'a> for SqlTypeWrapper<T> {
    fn from_sql(ty: &Type, raw: &'a [u8]) -> Result<Self, Box<dyn Error + Sync + Send>> {
        Ok(SqlTypeWrapper(T::from_sql_value(ty, raw)?))
    }

    fn from_sql_null(ty: &Type) -> Result<Self, Box<dyn Error + Sync + Send>> {
        Ok(SqlTypeWrapper(T::from_sql_null_value(ty)?))
    }

    fn accepts(ty: &Type) -> bool {
        T::accepts(ty)
    }
}

// ============================================================================
// 泛型实现 - Option<T> 和 IntoValue
// ============================================================================

/// 泛型实现：所有 `Option<T: SqlType>` 自动获得 `SqlType`
impl<T: SqlType> SqlType for Option<T> {
    fn to_sql_value(
        &self,
        ty: &Type,
        out: &mut BytesMut,
    ) -> Result<IsNull, Box<dyn Error + Sync + Send>> {
        match self {
            Some(value) => value.to_sql_value(ty, out),
            None => Ok(IsNull::Yes),
        }
    }

    fn from_sql_value(ty: &Type, raw: &[u8]) -> Result<Self, Box<dyn Error + Sync + Send>> {
        Ok(Some(T::from_sql_value(ty, raw)?))
    }

    fn from_sql_null_value(_ty: &Type) -> Result<Self, Box<dyn Error + Sync + Send>> {
        Ok(None)
    }

    fn accepts(ty: &Type) -> bool {
        T::accepts(ty)
    }
}

// ============================================================================
// Value - 类型擦除的 SQL 参数
// ============================================================================

/// 类型擦除的 SQL 参数值
pub struct Value(Box<dyn ToSql + Send + Sync>);

impl Value {
    pub fn new<T: ToSql + Send + Sync + 'static>(v: T) -> Self {
        Value(Box::new(v))
    }

    /// 获取 ToSql 引用，用于 tokio-postgres 参数绑定
    pub fn as_param(&self) -> &(dyn ToSql + Sync) {
        self.0.as_ref()
    }

    pub fn to_tokio_sql_param(
        self,
    ) -> Result<Box<dyn ToSql + Sync + Send + 'static>, crate::Error> {
        Ok(self.0)
    }
}

impl Debug for Value {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Value({:?})", self.0)
    }
}

// ============================================================================
// IntoValue trait - 泛型实现
// ============================================================================

/// 将 Rust 类型转换为 Value 的 trait
pub trait IntoValue {
    fn into_value(self) -> Value;
}

/// 泛型实现：所有 `SqlType` 自动获得 `IntoValue`
impl<T: SqlType + 'static> IntoValue for T {
    fn into_value(self) -> Value {
        Value::new(SqlTypeWrapper(self))
    }
}

// ============================================================================
// Json<T> - 强类型 JSON / JSONB 包装器
// ============================================================================

/// Strongly-typed wrapper for PostgreSQL `JSON` and `JSONB` columns.
///
/// Wraps any `serde::Serialize` / `serde::de::DeserializeOwned` Rust type so it can be used
/// directly in `#[derive(Domain)]`, `#[derive(Selectable)]`, `#[derive(Creatable)]`, query
/// builders, `#[sql]` functions, and [`crate::Executor`] methods without manually converting
/// to/from `serde_json::Value`.
///
/// Implements [`SqlType`], [`tokio_postgres::types::ToSql`], and
/// [`tokio_postgres::types::FromSql`] (supporting both `JSON` and `JSONB`), as well as
/// transparent `serde::Serialize` / `serde::Deserialize`, `Deref`, `DerefMut`, `AsRef`,
/// `AsMut`, and `From<T>`.
///
/// # Example
/// ```rust
/// use conservator::Json;
///
/// let wrapped = Json::new(vec!["alpha".to_string(), "beta".to_string()]);
/// assert_eq!(wrapped.len(), 2);
/// assert_eq!(wrapped.into_inner(), vec!["alpha", "beta"]);
/// ```
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default)]
pub struct Json<T>(pub T);

impl<T> Json<T> {
    /// Wrap a value for PostgreSQL `JSON` / `JSONB` serialization.
    pub fn new(value: T) -> Self {
        Self(value)
    }

    /// Consume the wrapper and return the inner value.
    pub fn into_inner(self) -> T {
        self.0
    }
}

impl<T> std::ops::Deref for Json<T> {
    type Target = T;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl<T> std::ops::DerefMut for Json<T> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.0
    }
}

impl<T> AsRef<T> for Json<T> {
    fn as_ref(&self) -> &T {
        &self.0
    }
}

impl<T> AsMut<T> for Json<T> {
    fn as_mut(&mut self) -> &mut T {
        &mut self.0
    }
}

impl<T> From<T> for Json<T> {
    fn from(value: T) -> Self {
        Self(value)
    }
}

impl<T: serde::Serialize> serde::Serialize for Json<T> {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        self.0.serialize(serializer)
    }
}

impl<'de, T: serde::Deserialize<'de>> serde::Deserialize<'de> for Json<T> {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        T::deserialize(deserializer).map(Self)
    }
}

impl<T: serde::Serialize + Debug + Sync> ToSql for Json<T> {
    fn to_sql(
        &self,
        ty: &Type,
        out: &mut BytesMut,
    ) -> Result<IsNull, Box<dyn Error + Sync + Send>> {
        tokio_postgres::types::Json(&self.0).to_sql(ty, out)
    }

    fn accepts(ty: &Type) -> bool {
        <tokio_postgres::types::Json<serde_json::Value> as ToSql>::accepts(ty)
    }

    to_sql_checked!();
}

impl<'a, T: serde::Deserialize<'a>> FromSql<'a> for Json<T> {
    fn from_sql(ty: &Type, raw: &'a [u8]) -> Result<Self, Box<dyn Error + Sync + Send>> {
        tokio_postgres::types::Json::<T>::from_sql(ty, raw).map(|j| Self(j.0))
    }

    fn accepts(ty: &Type) -> bool {
        <tokio_postgres::types::Json<serde_json::Value> as FromSql>::accepts(ty)
    }
}

impl<T> SqlType for Json<T>
where
    T: serde::Serialize + serde::de::DeserializeOwned + Debug + Send + Sync,
{
    fn to_sql_value(
        &self,
        ty: &Type,
        out: &mut BytesMut,
    ) -> Result<IsNull, Box<dyn Error + Sync + Send>> {
        ToSql::to_sql(self, ty, out)
    }

    fn from_sql_value(ty: &Type, raw: &[u8]) -> Result<Self, Box<dyn Error + Sync + Send>> {
        FromSql::from_sql(ty, raw)
    }

    fn accepts(ty: &Type) -> bool {
        <Self as ToSql>::accepts(ty)
    }
}

// ============================================================================
// 基础类型的 SqlType 实现（简化版宏）
// ============================================================================

/// 为已有 ToSql/FromSql 的类型实现 SqlType（只需一行）
macro_rules! impl_sql_type {
    ($($ty:ty),+ $(,)?) => {
        $(
            impl SqlType for $ty {
                fn to_sql_value(&self, ty: &Type, out: &mut BytesMut) -> Result<IsNull, Box<dyn Error + Sync + Send>> {
                    ToSql::to_sql(self, ty, out)
                }

                fn from_sql_value(ty: &Type, raw: &[u8]) -> Result<Self, Box<dyn Error + Sync + Send>> {
                    FromSql::from_sql(ty, raw)
                }

                fn accepts(ty: &Type) -> bool {
                    <Self as ToSql>::accepts(ty)
                }
            }
        )+
    };
}

// 一次性声明所有基础类型
impl_sql_type!(
    String,
    bool,
    i8,
    i16,
    i32,
    i64,
    u32,
    f32,
    f64,
    Vec<u8>,     // PostgreSQL BYTEA
    Vec<bool>,   // PostgreSQL BOOL[]
    Vec<i16>,    // PostgreSQL INT2[]
    Vec<i32>,    // PostgreSQL INT4[]
    Vec<i64>,    // PostgreSQL INT8[]
    Vec<f32>,    // PostgreSQL FLOAT4[]
    Vec<f64>,    // PostgreSQL FLOAT8[]
    Vec<String>, // PostgreSQL TEXT[]
    Vec<Uuid>,   // PostgreSQL UUID[]
    Uuid,
    chrono::NaiveDate,
    chrono::NaiveTime,
    chrono::NaiveDateTime,
    chrono::DateTime<chrono::Utc>,
    chrono::DateTime<chrono::Local>,
    chrono::DateTime<chrono::FixedOffset>,
    serde_json::Value,
    rust_decimal::Decimal,
);

#[cfg(test)]
mod test {
    use crate::{IntoValue, Json, Selectable, SqlTypeWrapper};
    use tokio_postgres::types::{FromSql, IsNull, ToSql, Type, private::BytesMut};

    #[test]
    fn test_sql_type_with_option() {
        // 验证 Option<T> 自动获得 SqlType
        #[allow(dead_code)]
        struct User {
            amount: Option<rust_decimal::Decimal>,
        }

        impl Selectable for User {
            const COLUMN_NAMES: &'static [&'static str] = &["amount"];

            fn from_row(row: &crate::Row) -> Result<Self, crate::Error> {
                Ok(Self {
                    amount: {
                        let wrapper: SqlTypeWrapper<_> = row.try_get("amount")?;
                        wrapper.0
                    },
                })
            }
        }
    }

    #[test]
    fn test_vector_and_naive_chrono_types_compile() {
        // Verify that vector and NaiveDate/NaiveTime/NaiveDateTime types convert to Value
        let _v1 = vec![1_i16, 2, 3].into_value();
        let _v2 = vec![1_i32, 2, 3].into_value();
        let _v3 = vec![1_i64, 2, 3].into_value();
        let _v4 = vec![1.0_f32, 2.0, 3.0].into_value();
        let _v5 = vec![1.0_f64, 2.0, 3.0].into_value();
        let _v6 = vec!["a".to_string(), "b".to_string()].into_value();
        let _v7 = vec![1_u8, 2, 3].into_value(); // BYTEA
        let _v8 = vec![true, false, true].into_value(); // BOOL[]
        let _v9 = vec![uuid::Uuid::new_v4(), uuid::Uuid::new_v4()].into_value(); // UUID[]

        let date = chrono::NaiveDate::from_ymd_opt(2026, 3, 15).unwrap();
        let time = chrono::NaiveTime::from_hms_opt(14, 30, 5).unwrap();
        let dt = chrono::NaiveDateTime::new(date, time);
        let _d = date.into_value();
        let _t = time.into_value();
        let _dt = dt.into_value();
        let _opt_d = Some(date).into_value();
        let _opt_uuids: Option<Vec<uuid::Uuid>> = None;
        let _ = _opt_uuids.into_value();
    }

    #[test]
    fn test_json_wrapper_wire_roundtrip_and_traits() {
        #[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
        struct Payload {
            title: String,
            count: u32,
        }

        let mut wrapped = Json::from(Payload {
            title: "demo".to_string(),
            count: 7,
        });
        assert_eq!(wrapped.title, "demo");
        wrapped.count = 42;
        assert_eq!(wrapped.as_ref().count, 42);
        wrapped.as_mut().title = "updated".to_string();

        // Transparent serde roundtrip
        let serialized = serde_json::to_string(&wrapped).unwrap();
        assert_eq!(serialized, r#"{"title":"updated","count":42}"#);
        let deserialized: Json<Payload> = serde_json::from_str(&serialized).unwrap();
        assert_eq!(deserialized, wrapped);

        // Type acceptance
        assert!(<Json<Payload> as ToSql>::accepts(&Type::JSON));
        assert!(<Json<Payload> as ToSql>::accepts(&Type::JSONB));
        assert!(!<Json<Payload> as ToSql>::accepts(&Type::TEXT));

        // JSON wire roundtrip
        let mut json_buf = BytesMut::new();
        assert!(matches!(
            wrapped.to_sql(&Type::JSON, &mut json_buf).unwrap(),
            IsNull::No
        ));
        let decoded_json = Json::<Payload>::from_sql(&Type::JSON, &json_buf).unwrap();
        assert_eq!(decoded_json, wrapped);

        // JSONB wire roundtrip (version byte 0x01 prefix)
        let mut jsonb_buf = BytesMut::new();
        assert!(matches!(
            wrapped.to_sql(&Type::JSONB, &mut jsonb_buf).unwrap(),
            IsNull::No
        ));
        assert_eq!(jsonb_buf[0], 1);
        let decoded_jsonb = Json::<Payload>::from_sql(&Type::JSONB, &jsonb_buf).unwrap();
        assert_eq!(decoded_jsonb, wrapped);

        // Rejects bad JSONB version byte
        let bad_ver = Json::<Payload>::from_sql(&Type::JSONB, b"\x02{}");
        assert!(bad_ver.is_err());

        // IntoValue works for Json<T> and Option<Json<T>>
        let _val = wrapped.clone().into_value();
        let _opt_val = Some(wrapped.clone()).into_value();
        let inner = wrapped.into_inner();
        assert_eq!(inner.count, 42);
    }
}
