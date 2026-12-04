// 测试：没有 #[domain(soft_delete)] 的实体不实现 SoftDeleteDomain，不能传给要求软删除列的泛型代码
use conservator::{Domain, Expression, SoftDeleteDomain};

#[derive(Debug, Domain)]
#[domain(table = "tags")]
pub struct Tag {
    #[domain(primary_key)]
    pub id: i32,
    pub label: String,
}

fn live_rows<D: SoftDeleteDomain>() -> Expression {
    D::SOFT_DELETE_COLUMN.is_null()
}

fn main() {
    let _ = live_rows::<Tag>();
}
