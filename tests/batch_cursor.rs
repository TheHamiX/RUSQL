use rusql::{
    catalog::Catalog,
    query::{scan, Cursor, CursorLimits},
    Error, Value,
};
use std::sync::Arc;

#[test]
fn generic_cursor_is_lazy_and_error_is_terminal_after_prior_data() {
    let rows = vec![
        Ok(vec![Value::Integer(1)]),
        Err(Error::new("late row error")),
        Ok(vec![Value::Integer(3)]),
    ];
    let mut cursor = Cursor::from_rows(
        rows.into_iter(),
        vec!["n".into()],
        CursorLimits {
            batch_rows: 1,
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(
        cursor.next_batch().unwrap().unwrap().to_rows(),
        vec![vec![Value::Integer(1)]]
    );
    assert_eq!(cursor.next_batch().unwrap_err().message, "late row error");
    assert!(cursor.next_batch().unwrap().is_none());
}

#[test]
fn sql_cursor_binds_even_empty_sources_and_streams_without_collecting_results() {
    let cat = Catalog::from_storage_string(
        "RUSQL\nTABLE\ttt\nCOL\ttn\tINTEGER\t0\t0\t0\t-\nROW\ti1\nROW\ti2\nROW\ti3\nENDTABLE\n",
    )
    .unwrap();
    let mut cursor = scan(
        Arc::new(cat),
        "SELECT n AS answer FROM t WHERE n > 1",
        CursorLimits {
            batch_rows: 1,
            ..Default::default()
        },
        17,
    )
    .unwrap();
    assert_eq!(cursor.columns(), &["answer"]);
    assert_eq!(cursor.schema_version(), 17);
    let a = cursor.next_batch().unwrap().unwrap();
    assert_eq!(a.to_rows(), vec![vec![Value::Integer(2)]]);
    assert_eq!(a.ordinals(), &[1]);
    assert_eq!(
        cursor.next_batch().unwrap().unwrap().to_rows(),
        vec![vec![Value::Integer(3)]]
    );
    assert!(cursor.next_batch().unwrap().is_none());
    let cat = Arc::new(
        Catalog::from_storage_string("RUSQL\nTABLE\ttt\nCOL\ttn\tINTEGER\t0\t0\t0\t-\nENDTABLE\n")
            .unwrap(),
    );
    assert!(scan(
        cat.clone(),
        "SELECT missing FROM t",
        CursorLimits::default(),
        0
    )
    .is_err());
    assert!(
        scan(cat, "SELECT COUNT(*) FROM t", CursorLimits::default(), 0)
            .unwrap_err()
            .message
            .contains("unsupported streaming")
    );
}
