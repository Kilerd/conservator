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

/// Items used by macro expansions (`embed_migrations!`). Not part of the public API: they are
/// exempt from semver and may change or disappear in any release.
#[doc(hidden)]
pub mod __private {
    pub use crate::migrate::{EmbeddedMigration, migrator_from_embedded};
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
/// query) gets the owner column with its Rust type, and the owner of a row value through
/// [`Self::owner`]. Combine it with [`SoftDeleteDomain`] to also hide soft-deleted rows.
///
/// # What the trait does not do
///
/// - It only exposes the column and the value; nothing is filtered automatically. The derived
///   [`Domain::find_by_pk`], [`Domain::fetch_one_by_pk`], [`Domain::fetch_all`],
///   [`Domain::delete_by_pk`] and [`Domain::save`] ignore the owner.
/// - [`Self::owner`] is the owner of the value in memory, not of the row that already has the same
///   primary key (or unique key) in the database. Checking it against the current owner guards a
///   plain `insert` (a key conflict fails with a unique violation instead of overwriting), but not
///   writes that match an existing row by key:
///   - [`Domain::save`] runs `UPDATE .. SET <every non-primary-key column> WHERE <pk> = $n`, with
///     no owner condition. A value with another owner's primary key and the current owner passes
///     the check and overwrites that row, moving it to the current owner. Do not call `save()` on
///     values whose primary key comes from untrusted input.
///   - `on_conflict_do_update` has no owner condition either, so do not use it for owner-scoped
///     upserts, unless the conflict target includes the owner column (a unique index on
///     `(owner, ..)`), so that a conflict with another owner's row fails instead of updating it.
///   - Update through `D::update().set(..).filter(D::OWNER_COLUMN.eq(current) & <pk filter>)` and
///     check that exactly one row was affected (see the example), or first lock the row in the
///     same transaction with an owner-scoped `select().for_update()` and then modify and write
///     back the value that select returned, not the incoming one.
/// - Keep the owner column `NOT NULL`. If the field is an `Option<T>`, `OWNER_COLUMN.eq(None)`
///   renders `"owner" = $1` with a `NULL` parameter, which matches no row: rows without an owner
///   are invisible to owner-scoped queries, not shared between owners.
///
/// # Example
///
/// ```
/// use chrono::{DateTime, Utc};
/// use conservator::{
///     Creatable, Domain, Error, Field, InsertBuilder, OwnedDomain, SelectBuilder,
///     SoftDeleteDomain, SqlResult,
/// };
/// use uuid::Uuid;
///
/// #[derive(Debug, Domain, Creatable)]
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
///
/// /// Plain insert of `row`, only if it belongs to the current owner. A primary-key conflict
/// /// fails with a unique violation, so this cannot overwrite another owner's row. (Use your own
/// /// authorization error type instead of `Error::InvalidQuery`.)
/// fn insert_owned<D>(current: &D::Owner, row: D) -> Result<InsertBuilder<D, D>, Error>
/// where
///     D: OwnedDomain + Creatable,
///     D::Owner: PartialEq,
/// {
///     if row.owner() != current {
///         return Err(Error::InvalidQuery("row belongs to another owner".to_string()));
///     }
///     Ok(row.insert::<D>()) // then e.g. `.returning_entity(&tx).await?`
/// }
///
/// let current_tenant = Uuid::new_v4();
/// let order = Order { id: 1, tenant_id: current_tenant, deleted_at: None, total_cents: 2_500 };
/// assert_eq!(order.owner(), &current_tenant);
/// assert!(insert_owned(&current_tenant, order).is_ok());
///
/// let foreign = Order { id: 2, tenant_id: Uuid::new_v4(), deleted_at: None, total_cents: 100 };
/// assert!(insert_owned(&current_tenant, foreign).is_err());
///
/// /// Updates match by key, so put the owner into the filter instead of checking `owner()`:
/// /// another owner's `id` then affects 0 rows. Only live rows match, so deleting twice is a
/// /// no-op that keeps the first deletion time. Run it with `.execute(&tx).await?` and treat
/// /// anything but 1 affected row as "not found".
/// fn soft_delete_owned<D>(current: D::Owner, id: D::PrimaryKey, at: D::DeletedAt) -> SqlResult
/// where
///     D: OwnedDomain + SoftDeleteDomain,
/// {
///     let pk: Field<D::PrimaryKey> = Field::new(D::PK_FIELD_NAME, D::TABLE_NAME, true);
///     D::update()
///         .set(D::SOFT_DELETE_COLUMN, Some(at))
///         .filter(D::OWNER_COLUMN.eq(current) & pk.eq(id) & D::SOFT_DELETE_COLUMN.is_null())
///         .build()
/// }
///
/// let update = soft_delete_owned::<Order>(current_tenant, 1, Utc::now());
/// assert_eq!(
///     update.sql,
///     "UPDATE orders SET \"deleted_at\" = $1 \
///      WHERE ((\"tenant_id\" = $2 AND \"id\" = $3) AND \"deleted_at\" IS NULL)"
/// );
/// ```
pub trait OwnedDomain: Domain {
    /// Rust type of the owner column (the type of the `#[domain(owner)]` field).
    type Owner: SqlType + 'static;

    /// The owner column, equal to the matching field of the inherent `Entity::COLUMNS`.
    const OWNER_COLUMN: Field<Self::Owner>;

    /// The owner of this value: the `#[domain(owner)]` field as held in memory.
    ///
    /// It says nothing about the row with the same primary key in the database, so it guards a
    /// plain insert but not `save()` or upserts (see the trait documentation).
    fn owner(&self) -> &Self::Owner;
}

/// A [`Domain`] whose rows are soft-deleted: a nullable column is set instead of deleting the
/// row, and `NULL` marks a live row.
///
/// `#[derive(Domain)]` implements this trait when one field is marked `#[domain(soft_delete)]`.
/// That field must be written as `Option<T>` (typically `Option<DateTime<Utc>>` for a
/// `deleted_at` column; a type alias of `Option<T>` is rejected), so generic code can always
/// filter live rows with `D::SOFT_DELETE_COLUMN.is_null()` and soft-delete them with
/// `D::update().set(D::SOFT_DELETE_COLUMN, Some(at))`. See [`OwnedDomain`] for an example.
///
/// As with [`OwnedDomain`], nothing is filtered automatically, and [`Domain::save`] writes the
/// soft-delete column back like any other column: saving a value loaded before the row was
/// soft-deleted restores the row.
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

    fn owned_by_current<D: OwnedDomain>(row: &D, current: &D::Owner) -> bool
    where
        D::Owner: PartialEq,
    {
        row.owner() == current
    }

    #[test]
    fn owner_accessor_returns_the_owner_field() {
        let tenant = Uuid::new_v4();
        let order = Order {
            id: 1,
            tenant_id: tenant,
            deleted_at: None,
            total_cents: 10,
        };
        assert_eq!(order.owner(), &tenant);
        assert!(owned_by_current(&order, &tenant));
        assert!(!owned_by_current(&order, &Uuid::nil()));

        // Owner on the primary key
        let row = Tenant {
            id: tenant,
            name: "acme".to_string(),
        };
        assert_eq!(OwnedDomain::owner(&row), &tenant);
    }

    #[test]
    fn marker_attributes_leave_other_generated_items_unchanged() {
        assert_eq!(
            <Order as crate::Selectable>::COLUMN_NAMES,
            &["id", "tenant_id", "deleted_at", "total_cents"]
        );
        assert_eq!(Order::PK_FIELD_NAME, "id");
        assert_eq!(Order::TABLE_NAME, "orders");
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
