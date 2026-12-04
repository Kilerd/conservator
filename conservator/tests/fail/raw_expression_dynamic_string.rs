use conservator::Expression;

fn main() {
    let dynamic_sql = String::from("\"spec\"->>'k' = 'v'");
    let _expr = Expression::raw(dynamic_sql, vec![]);
}
