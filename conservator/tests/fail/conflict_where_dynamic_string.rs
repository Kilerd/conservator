use conservator::ConflictTarget;

fn main() {
    let dynamic_predicate = String::from("deleted_at IS NULL");
    let _target = ConflictTarget::columns_where(["email"], dynamic_predicate);
}
