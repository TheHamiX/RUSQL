use rusql::query::{Budget, Cursor, CursorLimits};
use rusql::Value;

#[test]
fn reservations_share_one_limit_and_release_on_drop() {
    let budget = Budget::new(100);
    let a = budget.reserve(60).unwrap();
    assert!(budget.reserve(41).is_err());
    let b = budget.reserve(40).unwrap();
    assert_eq!(budget.used(), 100);
    drop(a);
    assert_eq!(budget.used(), 40);
    drop(b);
    assert_eq!(budget.used(), 0);
    assert_eq!(budget.peak(), 100);
}

#[test]
fn held_output_batches_charge_the_same_query_budget() {
    let limits = CursorLimits {
        batch_rows: 1,
        batch_bytes: 512,
        max_query_bytes: 550,
    };
    let mut cursor = Cursor::from_rows(
        (0..3).map(|_| Ok(vec![Value::Text("x".repeat(100))])),
        vec!["x".into()],
        limits,
    )
    .unwrap();
    let budget = cursor.budget().clone();
    let first = cursor.next_batch().unwrap().unwrap();
    assert!(budget.used() > 0);
    let result = cursor.next_batch();
    assert!(result.is_err());
    assert!(cursor.next_batch().unwrap().is_none());
    drop(first);
    drop(cursor);
    assert_eq!(budget.used(), 0);
}
