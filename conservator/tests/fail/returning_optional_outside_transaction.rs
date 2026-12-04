use conservator::{DeleteBuilder, Domain, PooledConnection, UpdateBuilder};

#[derive(Debug, Domain)]
#[domain(table = "users")]
pub struct User {
    #[domain(primary_key)]
    pub id: i32,
}

fn main() {
    let _ = UpdateBuilder::<User, true, true>::returning_optional::<PooledConnection>;
    let _ = DeleteBuilder::<User, true>::returning_optional::<PooledConnection>;
}
