// 测试：同一个字段不能同时标 #[domain(owner)] 和 #[domain(soft_delete)]
use conservator::Domain;

#[derive(Debug, Domain)]
#[domain(table = "notes")]
pub struct Note {
    #[domain(primary_key)]
    pub id: i32,
    #[domain(owner, soft_delete)]
    pub owner_id: Option<i64>,
}

fn main() {}
