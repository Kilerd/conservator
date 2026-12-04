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

// 软删除列写成完整路径 `std::option::Option<T>`
#[derive(Debug, Domain)]
#[domain(table = "archives")]
pub struct Archive {
    #[domain(primary_key)]
    pub id: i64,
    #[domain(owner)]
    pub tenant_id: Uuid,
    #[domain(soft_delete)]
    pub deleted_at: std::option::Option<DateTime<Utc>>,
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

fn belongs_to<D: OwnedDomain>(row: &D, current: &D::Owner) -> bool
where
    D::Owner: PartialEq,
{
    row.owner() == current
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

    let archives = scoped::<Archive>(Uuid::nil()).build();
    assert_eq!(
        archives.sql,
        "SELECT \"id\", \"tenant_id\", \"deleted_at\" FROM archives \
         WHERE (\"tenant_id\" = $1 AND \"deleted_at\" IS NULL)"
    );
    let archived: Field<Option<DateTime<Utc>>> = Archive::SOFT_DELETE_COLUMN;
    assert_eq!(archived.name, "deleted_at");

    // 实例访问器：写入前校验属主
    let tenant = Uuid::new_v4();
    let order = Order {
        id: 1,
        tenant_id: tenant,
        deleted_at: None,
        total_cents: 0,
    };
    assert!(belongs_to(&order, &tenant));
    assert!(!belongs_to(&order, &Uuid::nil()));
    let invoice = Invoice {
        id: 1,
        removed_at: None,
        account_id: 42,
    };
    assert_eq!(invoice.owner(), &42);

    let tenants = Tenant::select()
        .filter(owned_by::<Tenant>(Uuid::nil()))
        .build();
    assert_eq!(
        tenants.sql,
        "SELECT \"id\", \"name\" FROM tenants WHERE \"id\" = $1"
    );
    assert!(Tenant::OWNER_COLUMN.is_primary_key);
}
