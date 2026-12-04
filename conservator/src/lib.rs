// Allow using #[derive(Domain)] inside this crate
extern crate self as conservator;

use async_trait::async_trait;
pub use conservator_macro::{Creatable, Domain, Selectable, TextEnum, embed_migrations, sql};

// Re-export tokio_postgres types used by macros and error classification
pub use tokio_postgres::Row;
pub use tokio_postgres::error::SqlState;

mod builder;
mod conn;
mod error;
mod executor;
mod expression;
mod field;
mod migrate;
mod value;

pub use builder::{
    ConflictTarget, DeleteBuilder, InsertBuilder, InsertManyBuilder, IntoOrderByExpr,
    IntoOrderedField, JoinType, Order, OrderByExpr, OrderedField, RowLockStrength, RowLockWait,
    SelectBuilder, SelectColumn, UpdateBuilder, random,
};
pub use conn::{
    Connection, DEFAULT_STATEMENT_CACHE_CAPACITY, PooledConnection, SslMode, Transaction,
};
pub use error::Error;
pub use executor::{Executor, TransactionalExecutor};
pub use expression::{Expression, FieldInfo, Operator, SqlResult, Tuple2, Tuple3, tuple2, tuple3};
pub use field::{CompatibleField, Field, escape_like_pattern};
#[cfg(any(feature = "tls-rustls", feature = "tls-rustls-ring"))]
pub use tokio_postgres_rustls::MakeRustlsConnect;
pub use value::{IntoValue, Json, SqlType, SqlTypeWrapper, Value};

// Native migration support
pub use migrate::{
    AppliedInfo, AppliedMigration, MigrateError, MigrateReport, Migration, Migrator,
};

/// Items used by macro expansions (`embed_migrations!`, `#[derive(Domain)]`). Not part of the
/// public API: they are exempt from semver and may change or disappear in any release.
#[doc(hidden)]
pub mod __private {
    pub use crate::migrate::{EmbeddedMigration, migrator_from_embedded};

    /// Extracts `T` from the `Option<T>` type of a `#[domain(soft_delete)]` field.
    #[diagnostic::on_unimplemented(
        message = "`#[domain(soft_delete)]` needs an `Option<T>` field, but this field is `{Self}`",
        label = "soft-delete columns must be nullable: `NULL` marks a live row"
    )]
    pub trait NullableColumn {
        type Inner;
    }

    impl<T> NullableColumn for Option<T> {
        type Inner = T;
    }
}

pub type SingleNumberRow = (i32,);

/// 轻量级 trait，用于 SELECT 返回类型
///
/// 实现此 trait 的类型可以作为 `SelectBuilder.returning::<T>()` 的目标类型。
/// `#[derive(Selectable)]` 会自动生成此 trait 的实现。
pub trait Selectable: Sized + Send + Unpin {
    /// 所有列名（用于 SELECT 语句）
    const COLUMN_NAMES: &'static [&'static str];

    /// 从 `Row` 创建实例
    ///
    /// 这是 `Selectable` 的核心方法，用于将数据库行转换为 Rust 类型。
    fn from_row(row: &Row) -> Result<Self, Error>;
}

#[async_trait]
pub trait Domain: Selectable {
    const PK_FIELD_NAME: &'static str;
    const TABLE_NAME: &'static str;

    type PrimaryKey: IntoValue + Copy + Send + Sync;

    fn select() -> SelectBuilder<Self, Self> {
        SelectBuilder::<Self, Self>::new()
    }

    fn delete() -> DeleteBuilder<Self> {
        DeleteBuilder::<Self>::new()
    }

    fn update() -> UpdateBuilder<Self> {
        UpdateBuilder::<Self>::new()
    }

    fn insert<C: Creatable>(data: C) -> InsertBuilder<Self, C> {
        InsertBuilder::new(data)
    }
    fn insert_many<C: Creatable>(data: Vec<C>) -> InsertManyBuilder<Self, C> {
        InsertManyBuilder::new(data)
    }

    async fn find_by_pk<E: Executor>(
        pk: &Self::PrimaryKey,
        executor: &E,
    ) -> Result<Option<Self>, Error> {
        let pk_field: Field<Self::PrimaryKey> =
            Field::new(Self::PK_FIELD_NAME, Self::TABLE_NAME, true);
        Self::select()
            .filter(pk_field.eq(*pk))
            .optional(executor)
            .await
    }

    async fn fetch_one_by_pk<E: Executor>(
        pk: &Self::PrimaryKey,
        executor: &E,
    ) -> Result<Self, Error> {
        let pk_field: Field<Self::PrimaryKey> =
            Field::new(Self::PK_FIELD_NAME, Self::TABLE_NAME, true);
        Self::select().filter(pk_field.eq(*pk)).one(executor).await
    }

    async fn fetch_all<E: Executor>(executor: &E) -> Result<Vec<Self>, Error> {
        Self::select().all(executor).await
    }

    async fn delete_by_pk<E: Executor>(pk: &Self::PrimaryKey, executor: &E) -> Result<u64, Error> {
        let pk_field: Field<Self::PrimaryKey> =
            Field::new(Self::PK_FIELD_NAME, Self::TABLE_NAME, true);
        DeleteBuilder::<Self>::new()
            .filter(pk_field.eq(*pk))
            .execute(executor)
            .await
    }

    /// 更新实体到数据库
    ///
    /// 此方法由 `#[derive(Domain)]` 宏生成具体实现
    async fn save<E: Executor>(&self, executor: &E) -> Result<(), Error>;
}

/// A [`Domain`] whose rows belong to an owner, such as a tenant, an account, or a user.
///
/// `#[derive(Domain)]` implements this trait when one field is marked `#[domain(owner)]`.
/// The inherent `Entity::COLUMNS` constant is not reachable through a `D: Domain` bound, so this
/// trait is how generic code (for example a repository that adds the owner predicate to every
/// query) gets the owner column with its Rust type. Combine it with [`SoftDeleteDomain`] to also
/// hide soft-deleted rows.
///
/// # Example
///
/// ```
/// use chrono::{DateTime, Utc};
/// use conservator::{Domain, OwnedDomain, SelectBuilder, SoftDeleteDomain};
/// use uuid::Uuid;
///
/// #[derive(Debug, Domain)]
/// #[domain(table = "orders")]
/// pub struct Order {
///     #[domain(primary_key)]
///     pub id: i64,
///     #[domain(owner)]
///     pub tenant_id: Uuid,
///     #[domain(soft_delete)]
///     pub deleted_at: Option<DateTime<Utc>>,
///     pub total_cents: i64,
/// }
///
/// /// Live rows of any owned, soft-deletable entity that belong to `owner`.
/// fn scoped<D>(owner: D::Owner) -> SelectBuilder<D>
/// where
///     D: Domain + OwnedDomain + SoftDeleteDomain,
/// {
///     D::select()
///         .filter(D::OWNER_COLUMN.eq(owner))
///         .filter(D::SOFT_DELETE_COLUMN.is_null())
/// }
///
/// let query = scoped::<Order>(Uuid::nil())
///     .filter(Order::COLUMNS.total_cents.gt(1_000))
///     .build();
/// assert_eq!(
///     query.sql,
///     "SELECT \"id\", \"tenant_id\", \"deleted_at\", \"total_cents\" FROM orders \
///      WHERE ((\"tenant_id\" = $1 AND \"deleted_at\" IS NULL) AND \"total_cents\" > $2)"
/// );
/// assert_eq!(query.values.len(), 2);
/// ```
pub trait OwnedDomain: Domain {
    /// Rust type of the owner column (the type of the `#[domain(owner)]` field).
    type Owner: SqlType + 'static;

    /// The owner column, equal to the matching field of the inherent `Entity::COLUMNS`.
    const OWNER_COLUMN: Field<Self::Owner>;
}

/// A [`Domain`] whose rows are soft-deleted: a nullable column is set instead of deleting the
/// row, and `NULL` marks a live row.
///
/// `#[derive(Domain)]` implements this trait when one field is marked `#[domain(soft_delete)]`.
/// That field must be an `Option<T>` (typically `Option<DateTime<Utc>>` for a `deleted_at`
/// column), so generic code can always filter live rows with `D::SOFT_DELETE_COLUMN.is_null()`
/// and soft-delete them with `D::update().set(D::SOFT_DELETE_COLUMN, Some(at))`. See
/// [`OwnedDomain`] for an example.
pub trait SoftDeleteDomain: Domain {
    /// Rust type of the soft-delete marker: the `T` of the `Option<T>` field.
    type DeletedAt: SqlType + 'static;

    /// The soft-delete column, equal to the matching field of the inherent `Entity::COLUMNS`.
    const SOFT_DELETE_COLUMN: Field<Option<Self::DeletedAt>>;
}

pub trait Creatable: Send + Sized {
    fn get_columns(&self) -> &str;
    fn get_insert_sql(&self) -> &str;
    fn get_batch_insert_sql(&self, idx: usize) -> String;

    /// 获取参数值列表（用于 tokio-postgres）
    fn get_values(&self) -> Vec<Value>;

    /// 获取批量插入的参数值列表（用于 tokio-postgres）
    fn get_batch_values(&self, idx: usize) -> Vec<Value>;

    /// 创建 InsertBuilder 用于插入数据
    fn insert<T: Domain>(self) -> InsertBuilder<T, Self> {
        InsertBuilder::new(self)
    }
}

#[cfg(test)]
mod test {
    #[test]
    fn compile_fail() {
        let t = trybuild::TestCases::new();
        t.compile_fail("tests/fail/*.rs");
    }

    #[test]
    fn compile_pass() {
        let t = trybuild::TestCases::new();
        t.pass("tests/pass/*.rs");
    }
}

#[cfg(test)]
mod scoped_columns_test {
    use crate::{Domain, Expression, Field, FieldInfo, OwnedDomain, SoftDeleteDomain, SqlResult};
    use chrono::{DateTime, Utc};
    use uuid::Uuid;

    #[derive(Debug, Domain)]
    #[domain(table = "orders")]
    #[allow(dead_code)]
    struct Order {
        #[domain(primary_key)]
        id: i64,
        #[domain(owner)]
        tenant_id: Uuid,
        #[domain(soft_delete)]
        deleted_at: Option<DateTime<Utc>>,
        total_cents: i64,
    }

    /// Owner column on the primary key, combined in one attribute list.
    #[derive(Debug, Domain)]
    #[domain(table = "tenants")]
    #[allow(dead_code)]
    struct Tenant {
        #[domain(primary_key, owner)]
        id: Uuid,
        name: String,
    }

    /// Soft-delete marker only, with a non-timestamp payload.
    #[derive(Debug, Domain)]
    #[domain(table = "notes")]
    #[allow(dead_code)]
    struct Note {
        #[domain(primary_key)]
        id: i32,
        #[domain(soft_delete)]
        archived_by: Option<i64>,
    }

    fn live_rows_of<D: OwnedDomain + SoftDeleteDomain>(owner: D::Owner) -> Expression {
        D::OWNER_COLUMN.eq(owner) & D::SOFT_DELETE_COLUMN.is_null()
    }

    fn soft_delete_where<D: OwnedDomain + SoftDeleteDomain>(
        owner: D::Owner,
        at: D::DeletedAt,
        row: Expression,
    ) -> SqlResult {
        D::update()
            .set(D::SOFT_DELETE_COLUMN, Some(at))
            .filter(live_rows_of::<D>(owner) & row)
            .build()
    }

    #[test]
    fn marker_columns_match_inherent_columns() {
        let owner: Field<Uuid> = <Order as OwnedDomain>::OWNER_COLUMN;
        assert_eq!(owner.info(), Order::COLUMNS.tenant_id.info());
        assert_eq!(owner.info(), FieldInfo::new("tenant_id", "orders", false));

        let deleted: Field<Option<DateTime<Utc>>> = <Order as SoftDeleteDomain>::SOFT_DELETE_COLUMN;
        assert_eq!(deleted.info(), Order::COLUMNS.deleted_at.info());
        assert_eq!(
            deleted.info(),
            FieldInfo::new("deleted_at", "orders", false)
        );

        let tenant_owner: Field<Uuid> = <Tenant as OwnedDomain>::OWNER_COLUMN;
        assert_eq!(tenant_owner.info(), FieldInfo::new("id", "tenants", true));
        assert_eq!(Tenant::PK_FIELD_NAME, "id");

        let archived: Field<Option<i64>> = <Note as SoftDeleteDomain>::SOFT_DELETE_COLUMN;
        assert_eq!(
            archived.info(),
            FieldInfo::new("archived_by", "notes", false)
        );
    }

    #[test]
    fn marker_attributes_leave_other_generated_items_unchanged() {
        assert_eq!(
            <Order as crate::Selectable>::COLUMN_NAMES,
            &["id", "tenant_id", "deleted_at", "total_cents"]
        );
        assert_eq!(Order::PK_FIELD_NAME, "id");
        assert_eq!(Order::TABLE_NAME, "orders");
        assert!(!Order::COLUMNS.tenant_id.is_primary_key);
    }

    #[test]
    fn generic_scope_applies_to_select_update_and_delete() {
        let select = Order::select()
            .filter(live_rows_of::<Order>(Uuid::nil()))
            .build();
        assert_eq!(
            select.sql,
            "SELECT \"id\", \"tenant_id\", \"deleted_at\", \"total_cents\" FROM orders \
             WHERE (\"tenant_id\" = $1 AND \"deleted_at\" IS NULL)"
        );
        assert_eq!(select.values.len(), 1);

        let update = soft_delete_where::<Order>(Uuid::nil(), Utc::now(), Order::COLUMNS.id.eq(7));
        assert_eq!(
            update.sql,
            "UPDATE orders SET \"deleted_at\" = $1 \
             WHERE ((\"tenant_id\" = $2 AND \"deleted_at\" IS NULL) AND \"id\" = $3)"
        );
        assert_eq!(update.values.len(), 3);

        let delete = Order::delete()
            .filter(live_rows_of::<Order>(Uuid::nil()))
            .build();
        assert_eq!(
            delete.sql,
            "DELETE FROM orders WHERE (\"tenant_id\" = $1 AND \"deleted_at\" IS NULL)"
        );
        assert_eq!(delete.values.len(), 1);
    }
}
