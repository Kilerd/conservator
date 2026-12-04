// 测试：#[domain(soft_delete)] 字段必须是 Option<T>（NULL 表示未删除）
use conservator::Domain;

#[derive(Debug, Domain)]
#[domain(table = "notes")]
pub struct Note {
    #[domain(primary_key)]
    pub id: i32,
    #[domain(soft_delete)]
    pub deleted: bool,
}

fn main() {}
