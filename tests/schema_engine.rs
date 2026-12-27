use rusql::ast::{AlterTableAction, ColumnDef, Statement};
use rusql::{DataType, MemoryDatabase as Database, QueryResult, Value};

fn alter(db: &mut Database, name: &str, action: AlterTableAction) -> rusql::Result<QueryResult> {
    db.execute(Statement::AlterTable {
        name: name.to_string(),
        action,
    })
}

fn drop_index(
    db: &mut Database,
    name: &str,
    table: Option<&str>,
    if_exists: bool,
) -> rusql::Result<QueryResult> {
    db.execute(Statement::DropIndex {
        name: name.to_string(),
        table: table.map(str::to_string),
        if_exists,
    })
}

fn column(name: &str, ty: DataType, default: Option<Value>) -> ColumnDef {
    ColumnDef {
        name: name.to_string(),
        data_type: ty,
        default,
        not_null: false,
        primary_key: false,
        unique: false,
        autoincrement: false,
        collation: None,
        hidden: false,
    }
}

fn rows(db: &mut Database, sql: &str) -> Vec<Vec<Value>> {
    match db.execute_sql(sql).unwrap().pop().unwrap() {
        QueryResult::Select { rows, .. } => rows,
        result => panic!("expected rows, got {result:?}"),
    }
}

#[test]
fn direct_ast_renames_preserve_rows_custom_indexes_and_constraints() {
    let mut db = Database::new();
    db.execute_sql("CREATE TABLE t (id INTEGER PRIMARY KEY, name TEXT UNIQUE, n INTEGER); INSERT INTO t VALUES (1, 'one', 4), (2, 'two', 5); CREATE INDEX custom ON t (name, n)").unwrap();
    alter(
        &mut db,
        "T",
        AlterTableAction::RenameColumn {
            old_name: "NAME".into(),
            new_name: "Label".into(),
        },
    )
    .unwrap();
    alter(&mut db, "t", AlterTableAction::RenameTo("Renamed".into())).unwrap();
    assert_eq!(db.table_names(), vec!["renamed"]);
    let schema = db.schema_text();
    assert!(schema.contains("\"renamed_id_uniq\""));
    assert!(schema.contains("\"renamed_label_uniq\""));
    assert!(schema.contains("\"custom\" ON \"renamed\" (\"label\", \"n\")"));
    assert_eq!(
        rows(&mut db, "SELECT label FROM renamed WHERE id = 2"),
        vec![vec![Value::Text("two".into())]]
    );
    assert!(db
        .execute_sql("INSERT INTO renamed VALUES (3, 'two', 6)")
        .is_err());
    assert!(db
        .execute_sql("INSERT INTO renamed VALUES (NULL, 'new', 6)")
        .is_err());
}

#[test]
fn canonical_rename_collisions_are_atomic() {
    let mut db = Database::new();
    db.execute_sql("CREATE TABLE t (a INTEGER UNIQUE, b INTEGER); INSERT INTO t VALUES (1,2); CREATE INDEX u_a_uniq ON t (b); CREATE INDEX t_c_uniq ON t (b); CREATE TABLE occupied (x TEXT)").unwrap();
    let original = db.schema_text();
    for action in [
        AlterTableAction::RenameTo("u".into()),
        AlterTableAction::RenameTo("occupied".into()),
        AlterTableAction::RenameColumn {
            old_name: "a".into(),
            new_name: "c".into(),
        },
        AlterTableAction::RenameColumn {
            old_name: "a".into(),
            new_name: "b".into(),
        },
    ] {
        assert!(alter(&mut db, "t", action).is_err());
        assert_eq!(db.schema_text(), original);
        assert_eq!(
            rows(&mut db, "SELECT * FROM t"),
            vec![vec![Value::Integer(1), Value::Integer(2)]]
        );
    }
}

#[test]
fn custom_index_reusing_a_canonical_name_is_not_renamed() {
    let mut db = Database::new();
    db.execute_sql(
        "CREATE TABLE t (a INTEGER UNIQUE, b INTEGER); CREATE UNIQUE INDEX backup ON t(a)",
    )
    .unwrap();
    drop_index(&mut db, "t_a_uniq", Some("t"), false).unwrap();
    db.execute_sql("CREATE INDEX t_a_uniq ON t(b)").unwrap();
    alter(
        &mut db,
        "t",
        AlterTableAction::RenameColumn {
            old_name: "a".into(),
            new_name: "c".into(),
        },
    )
    .unwrap();
    alter(&mut db, "t", AlterTableAction::RenameTo("u".into())).unwrap();
    let schema = db.schema_text();
    assert!(schema.contains("\"t_a_uniq\" ON \"u\" (\"b\")"));
    assert!(schema.contains("\"backup\" ON \"u\" (\"c\")"));
    assert!(drop_index(&mut db, "u_c_uniq", Some("u"), false).is_err());
}

#[test]
fn adding_columns_coerces_defaults_and_rejects_invalid_backfill_atomically() {
    let mut db = Database::new();
    db.execute_sql("CREATE TABLE t (id INTEGER PRIMARY KEY); INSERT INTO t VALUES (1), (2)")
        .unwrap();
    let mut added = column("Count", DataType::Integer, Some(Value::Text("42".into())));
    added.not_null = true;
    alter(&mut db, "t", AlterTableAction::AddColumn(added)).unwrap();
    assert_eq!(
        rows(&mut db, "SELECT count FROM t ORDER BY id"),
        vec![vec![Value::Integer(42)], vec![Value::Integer(42)]]
    );
    let before = db.schema_text();
    let mut unique = column("u", DataType::Integer, Some(Value::Integer(7)));
    unique.unique = true;
    let mut required = column("required", DataType::Text, None);
    required.not_null = true;
    let mut other_pk = column("another_pk", DataType::Integer, Some(Value::Integer(9)));
    other_pk.primary_key = true;
    for added in [
        unique,
        required,
        other_pk,
        column(
            "bad",
            DataType::Integer,
            Some(Value::Text("not a number".into())),
        ),
        column("ID", DataType::Text, None),
    ] {
        assert!(alter(&mut db, "t", AlterTableAction::AddColumn(added)).is_err());
        assert_eq!(db.schema_text(), before);
    }
    let mut nullable_unique = column("u", DataType::Integer, None);
    nullable_unique.unique = true;
    alter(&mut db, "t", AlterTableAction::AddColumn(nullable_unique)).unwrap();
    assert_eq!(
        rows(&mut db, "SELECT u FROM t ORDER BY id"),
        vec![vec![Value::Null], vec![Value::Null]]
    );
}

#[test]
fn primary_key_can_be_added_to_an_empty_table() {
    let mut db = Database::new();
    db.execute_sql("CREATE TABLE t (label TEXT)").unwrap();
    let mut key = column("id", DataType::Integer, None);
    key.primary_key = true;
    alter(&mut db, "t", AlterTableAction::AddColumn(key)).unwrap();
    assert!(db
        .execute_sql("INSERT INTO t (label) VALUES ('one')")
        .is_err());
    db.execute_sql("INSERT INTO t VALUES ('one', 1)").unwrap();
    assert!(db.execute_sql("INSERT INTO t VALUES ('two', 1)").is_err());
}

#[test]
fn dropping_columns_preserves_positions_and_rejects_dependencies() {
    let mut db = Database::new();
    db.execute_sql("CREATE TABLE t (id INTEGER PRIMARY KEY, unused TEXT, n INTEGER); INSERT INTO t VALUES (1, 'ignore', 7); CREATE INDEX n_idx ON t(n)").unwrap();
    let original = db.schema_text();
    for name in ["id", "n", "missing"] {
        assert!(alter(&mut db, "t", AlterTableAction::DropColumn(name.into())).is_err());
        assert_eq!(db.schema_text(), original);
    }
    alter(&mut db, "t", AlterTableAction::DropColumn("unused".into())).unwrap();
    assert_eq!(
        rows(&mut db, "SELECT id,n FROM t WHERE n = 7"),
        vec![vec![Value::Integer(1), Value::Integer(7)]]
    );
    drop_index(&mut db, "n_idx", Some("t"), false).unwrap();
    alter(&mut db, "t", AlterTableAction::DropColumn("n".into())).unwrap();
    assert!(alter(&mut db, "t", AlterTableAction::DropColumn("id".into())).is_err());
}

#[test]
fn drop_index_resolves_names_and_preserves_constraint_backing() {
    let mut db = Database::new();
    db.execute_sql("CREATE TABLE a (id INTEGER PRIMARY KEY); CREATE TABLE b (id INTEGER); CREATE INDEX shared ON a(id); CREATE INDEX shared ON b(id)").unwrap();
    assert!(drop_index(&mut db, "shared", None, true).is_err());
    drop_index(&mut db, "SHARED", Some("A"), false).unwrap();
    drop_index(&mut db, "shared", None, false).unwrap();
    assert!(drop_index(&mut db, "shared", None, false).is_err());
    drop_index(&mut db, "shared", None, true).unwrap();
    assert!(drop_index(&mut db, "a_id_uniq", Some("a"), false).is_err());
    db.execute_sql("CREATE UNIQUE INDEX backup ON a(id)")
        .unwrap();
    drop_index(&mut db, "a_id_uniq", None, false).unwrap();
    assert!(drop_index(&mut db, "backup", None, false).is_err());
    db.execute_sql("INSERT INTO a VALUES (1)").unwrap();
    assert!(db.execute_sql("INSERT INTO a VALUES (1)").is_err());
}

#[test]
fn malformed_direct_ast_identifiers_fail_without_changes() {
    let mut db = Database::new();
    db.execute_sql("CREATE TABLE t (n INTEGER)").unwrap();
    let before = db.schema_text();
    for action in [
        AlterTableAction::RenameTo(String::new()),
        AlterTableAction::RenameColumn {
            old_name: String::new(),
            new_name: "x".into(),
        },
        AlterTableAction::RenameColumn {
            old_name: "n".into(),
            new_name: String::new(),
        },
        AlterTableAction::AddColumn(column("", DataType::Text, None)),
        AlterTableAction::DropColumn(String::new()),
    ] {
        assert!(alter(&mut db, "t", action).is_err());
        assert_eq!(db.schema_text(), before);
    }
    assert!(alter(&mut db, "", AlterTableAction::RenameTo("x".into())).is_err());
    assert!(drop_index(&mut db, "", None, true).is_err());
    assert!(drop_index(&mut db, "missing", Some(""), true).is_err());
    assert_eq!(db.schema_text(), before);
}
