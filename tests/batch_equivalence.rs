use rusql::query::{Batch, Budget, ColumnData};
use rusql::Value;

#[test]
fn typed_columns_preserve_nulls_binary_and_exact_numeric_values() {
    let budget = Budget::new(100_000);
    let rows = vec![
        vec![
            Value::Integer(9_007_199_254_740_993),
            Value::Text("a\0é".into()),
            Value::Blob(vec![0, 255]),
            Value::Null,
        ],
        vec![
            Value::Null,
            Value::Text(String::new()),
            Value::Null,
            Value::Real(-0.0),
        ],
    ];
    let batch = Batch::from_rows(rows.clone(), vec![4, 9], &budget, 10_000).unwrap();
    assert!(matches!(batch.columns()[0].data, ColumnData::Integer(_)));
    assert!(batch.columns()[0].is_null(1));
    assert_eq!(batch.to_rows(), rows);
    assert_eq!(batch.ordinals(), &[4, 9]);
    drop(batch);
    assert_eq!(budget.used(), 0);
}

#[test]
fn batch_rejects_row_and_byte_overflow_without_leaking_reservations() {
    let budget = Budget::new(1_000_000);
    assert!(Batch::from_rows(
        vec![vec![Value::Null]; 1025],
        vec![0; 1025],
        &budget,
        1_000_000
    )
    .is_err());
    assert!(Batch::from_rows(
        vec![vec![Value::Text("x".repeat(100))]],
        vec![0],
        &budget,
        10
    )
    .is_err());
    assert_eq!(budget.used(), 0);
}
