// 测试：主键不能是 #[domain(soft_delete)] 列
use conservator::Domain;

#[derive(Debug, Domain)]
#[domain(table = "notes")]
pub struct Note {
    #[domain(primary_key, soft_delete)]
    pub id: Option<i32>,
    pub body: String,
}

fn main() {}
