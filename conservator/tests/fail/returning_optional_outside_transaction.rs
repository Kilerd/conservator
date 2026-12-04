use conservator::{Domain, PooledConnection};

#[derive(Debug, Domain)]
#[domain(table = "users")]
pub struct User {
    #[domain(primary_key)]
    pub id: i32,
    pub name: String,
}

async fn update_outside_tx(pool: &PooledConnection) {
    let _ = User::update()
        .set(User::COLUMNS.name, "alice".to_string())
        .filter(User::COLUMNS.id.eq(1))
        .returning_optional(pool)
        .await;
}

async fn delete_outside_tx(pool: &PooledConnection) {
    let _ = User::delete()
        .filter(User::COLUMNS.id.eq(1))
        .returning_optional(pool)
        .await;
}

fn main() {}
