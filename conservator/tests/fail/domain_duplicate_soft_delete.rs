// 测试：#[domain(soft_delete)] 只能标在一个字段上
use chrono::{DateTime, Utc};
use conservator::Domain;

#[derive(Debug, Domain)]
#[domain(table = "notes")]
pub struct Note {
    #[domain(primary_key)]
    pub id: i32,
    #[domain(soft_delete)]
    pub deleted_at: Option<DateTime<Utc>>,
    #[domain(soft_delete)]
    pub archived_at: Option<DateTime<Utc>>,
}

fn main() {}
