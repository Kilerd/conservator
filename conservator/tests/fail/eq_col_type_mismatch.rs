use conservator::Field;

fn main() {
    let user_id: Field<i32> = Field::new("id", "users", true);
    let user_name: Field<String> = Field::new("name", "users", false);
    let _expr = user_id.eq_col(user_name);
}
