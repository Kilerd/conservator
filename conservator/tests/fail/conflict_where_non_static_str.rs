use conservator::ConflictTarget;

fn main() {
    let dynamic_predicate = String::from("deleted_at IS NULL");
    let _target =
        ConflictTarget::ColumnsWhere(vec!["email".to_string()], dynamic_predicate.as_str());
}
