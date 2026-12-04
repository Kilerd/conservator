// 测试：没有 #[domain(owner)] 的实体不实现 OwnedDomain，不能传给要求属主列的泛型代码
use conservator::{Domain, Expression, OwnedDomain};

#[derive(Debug, Domain)]
#[domain(table = "tags")]
pub struct Tag {
    #[domain(primary_key)]
    pub id: i32,
    pub label: String,
}

fn owned_by<D: OwnedDomain>(owner: D::Owner) -> Expression {
    D::OWNER_COLUMN.eq(owner)
}

fn main() {
    let _ = owned_by::<Tag>(1);
}
