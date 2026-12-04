// 测试：#[domain(owner)] 只能标在一个字段上
use conservator::Domain;

#[derive(Debug, Domain)]
#[domain(table = "transfers")]
pub struct Transfer {
    #[domain(primary_key)]
    pub id: i32,
    #[domain(owner)]
    pub from_account: i64,
    #[domain(owner)]
    pub to_account: i64,
}

fn main() {}
