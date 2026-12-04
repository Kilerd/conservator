use conservator::{Domain, Expression};

#[derive(Debug, Domain)]
#[domain(table = "orders")]
pub struct Order {
    #[domain(primary_key)]
    pub id: i32,
}

fn main() {
    let table = String::from("users");
    let _query = Order::select().join(table.as_str(), Expression::raw("TRUE", vec![]));
}
