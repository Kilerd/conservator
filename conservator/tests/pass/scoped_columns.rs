// 测试：#[domain(owner)] / #[domain(soft_delete)] 让泛型代码只靠 trait 拿到类型化的列
use chrono::{DateTime, NaiveDateTime, Utc};
use conservator::{Domain, Expression, Field, OwnedDomain, SelectBuilder, SoftDeleteDomain};
use uuid::Uuid;

#[derive(Debug, Domain)]
#[domain(table = "orders")]
pub struct Order {
    #[domain(primary_key)]
    pub id: i64,
    #[domain(owner)]
    pub tenant_id: Uuid,
    #[domain(soft_delete)]
    pub deleted_at: Option<DateTime<Utc>>,
    pub total_cents: i64,
}

// 不同的属主列类型和软删除列类型
#[derive(Debug, Domain)]
#[domain(table = "invoices")]
pub struct Invoice {
    #[domain(primary_key)]
    pub id: i32,
    #[domain(soft_delete)]
    pub removed_at: Option<NaiveDateTime>,
    #[domain(owner)]
    pub account_id: i64,
}

// 只有属主列
#[derive(Debug, Domain)]
#[domain(table = "tenants")]
pub struct Tenant {
    #[domain(primary_key, owner)]
    pub id: Uuid,
    pub name: String,
}

fn owned_by<D: OwnedDomain>(owner: D::Owner) -> Expression {
    D::OWNER_COLUMN.eq(owner)
}

fn scoped<D>(owner: D::Owner) -> SelectBuilder<D>
where
    D: Domain + OwnedDomain + SoftDeleteDomain,
{
    D::select()
        .filter(owned_by::<D>(owner))
        .filter(D::SOFT_DELETE_COLUMN.is_null())
}

fn main() {
    let owner: Field<Uuid> = Order::OWNER_COLUMN;
    assert_eq!(owner.name, "tenant_id");
    assert_eq!(owner.table, "orders");
    let deleted: Field<Option<DateTime<Utc>>> = Order::SOFT_DELETE_COLUMN;
    assert_eq!(deleted.name, "deleted_at");

    let orders = scoped::<Order>(Uuid::nil()).build();
    assert_eq!(
        orders.sql,
        "SELECT \"id\", \"tenant_id\", \"deleted_at\", \"total_cents\" FROM orders \
         WHERE (\"tenant_id\" = $1 AND \"deleted_at\" IS NULL)"
    );

    let invoices = scoped::<Invoice>(42).build();
    assert_eq!(
        invoices.sql,
        "SELECT \"id\", \"removed_at\", \"account_id\" FROM invoices \
         WHERE (\"account_id\" = $1 AND \"removed_at\" IS NULL)"
    );

    let tenants = Tenant::select()
        .filter(owned_by::<Tenant>(Uuid::nil()))
        .build();
    assert_eq!(
        tenants.sql,
        "SELECT \"id\", \"name\" FROM tenants WHERE \"id\" = $1"
    );
    assert!(Tenant::OWNER_COLUMN.is_primary_key);
}
