use conservator::Domain;

#[derive(Debug, Domain)]
#[domain(table = "users")]
pub struct User {
    #[domain(primary_key)]
    pub id: i32,
    pub name: String,
}

fn main() {
    let dynamic_expr = String::from("upper(\"name\")");
    let _builder = User::update()
        .set_raw(User::COLUMNS.name, dynamic_expr, vec![])
        .filter(User::COLUMNS.id.eq(1));
}
