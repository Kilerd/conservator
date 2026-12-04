use conservator::{Creatable, Domain};

#[derive(Debug, Domain)]
#[domain(table = "users")]
pub struct User {
    #[domain(primary_key)]
    pub id: i32,
    pub name: String,
}

#[derive(Creatable)]
pub struct CreateUser {
    pub name: String,
}

fn main() {
    let dynamic_expr = String::from("upper('a')");
    let _builder = CreateUser {
        name: "a".to_string(),
    }
    .insert::<User>()
    .set_raw(User::COLUMNS.name, dynamic_expr, vec![]);
}
