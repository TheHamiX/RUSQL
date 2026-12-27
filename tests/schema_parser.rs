use rusql::ast::{AlterTableAction, ColumnDef, Statement};
use rusql::parser::parse_statements;
use rusql::{DataType, Value};

fn statement(sql: &str) -> Statement {
    let mut statements = parse_statements(sql).unwrap();
    assert_eq!(statements.len(), 1, "{sql}");
    statements.remove(0)
}

#[test]
fn rename_table_parses_names_and_case() {
    assert_eq!(
        statement("AlTeR TaBlE Users ReNaMe To Customers;"),
        Statement::AlterTable {
            name: "users".into(),
            action: AlterTableAction::RenameTo("customers".into()),
        }
    );
    assert_eq!(
        statement("ALTER TABLE \"select\" RENAME TO `with space`"),
        Statement::AlterTable {
            name: "select".into(),
            action: AlterTableAction::RenameTo("with space".into()),
        }
    );
}

#[test]
fn rename_column_accepts_optional_column_keyword() {
    let expected = Statement::AlterTable {
        name: "users".into(),
        action: AlterTableAction::RenameColumn {
            old_name: "name".into(),
            new_name: "full name".into(),
        },
    };
    for sql in [
        "ALTER TABLE users RENAME COLUMN name TO \"Full Name\";",
        "ALTER TABLE users RENAME name TO \"Full Name\"",
    ] {
        assert_eq!(statement(sql), expected);
    }
    assert_eq!(
        statement("ALTER TABLE \"table\" RENAME COLUMN \"column\" TO \"to\""),
        Statement::AlterTable {
            name: "table".into(),
            action: AlterTableAction::RenameColumn {
                old_name: "column".into(),
                new_name: "to".into(),
            },
        }
    );
}

#[test]
fn add_column_reuses_column_type_constraint_and_default_parsing() {
    let expected = Statement::AlterTable {
        name: "users".into(),
        action: AlterTableAction::AddColumn(ColumnDef {
            name: "age".into(),
            data_type: DataType::Integer,
            not_null: true,
            primary_key: false,
            unique: true,
            default: Some(Value::Integer(-7)),
            autoincrement: false,
            collation: None,
            hidden: false,
        }),
    };
    for sql in [
        "ALTER TABLE users ADD COLUMN age INT NOT NULL DEFAULT -7 UNIQUE;",
        "ALTER TABLE users ADD age INTEGER UNIQUE DEFAULT -7 NOT NULL",
    ] {
        assert_eq!(statement(sql), expected);
    }
    assert!(matches!(
        statement("ALTER TABLE t ADD \"primary\" BOOLEAN DEFAULT TRUE PRIMARY KEY"),
        Statement::AlterTable {
            action: AlterTableAction::AddColumn(ColumnDef {
                data_type: DataType::Boolean,
                primary_key: true,
                not_null: true,
                default: Some(Value::Boolean(true)),
                ..
            }),
            ..
        }
    ));
    assert!(matches!(
        statement("ALTER TABLE t ADD COLUMN note TEXT DEFAULT 'it''s ready'"),
        Statement::AlterTable {
            action: AlterTableAction::AddColumn(ColumnDef { default: Some(Value::Text(value)), .. }),
            ..
        } if value == "it's ready"
    ));
}

#[test]
fn without_rowid_requires_a_primary_key_and_uses_the_native_layout() {
    for sql in [
        "CREATE TABLE t(k TEXT PRIMARY KEY, v INTEGER) WITHOUT ROWID",
        "CREATE TABLE t(k TEXT, v INTEGER, PRIMARY KEY(k)) WITHOUT ROWID, STRICT",
    ] {
        assert!(matches!(
            statement(sql),
            Statement::CreateTable { .. } | Statement::CreateConstrainedTable { .. }
        ));
    }
    for sql in [
        "CREATE TABLE t(v INTEGER) WITHOUT ROWID",
        "CREATE TABLE t(id INTEGER PRIMARY KEY AUTOINCREMENT, v INT) WITHOUT ROWID",
        "CREATE TABLE t(id INTEGER PRIMARY KEY) WITHOUT",
    ] {
        assert!(parse_statements(sql).is_err(), "{sql}");
    }
    let mut db = rusql::MemoryDatabase::new();
    db.execute_sql(
        "CREATE TABLE t(k TEXT PRIMARY KEY, v INTEGER) WITHOUT ROWID;
         INSERT INTO t VALUES('a', 2), ('b', 3);",
    )
    .unwrap();
    let row = db
        .query_params("SELECT v FROM t WHERE k = ?", &[Value::Text("b".into())])
        .unwrap()
        .next()
        .unwrap()
        .unwrap();
    assert_eq!(row, vec![Value::Integer(3)]);
}

#[test]
fn drop_column_accepts_optional_column_keyword() {
    let expected = Statement::AlterTable {
        name: "users".into(),
        action: AlterTableAction::DropColumn("age".into()),
    };
    assert_eq!(statement("ALTER TABLE users DROP COLUMN Age;"), expected);
    assert_eq!(statement("ALTER TABLE users DROP age"), expected);
    assert_eq!(
        statement("ALTER TABLE \"table\" DROP \"column\""),
        Statement::AlterTable {
            name: "table".into(),
            action: AlterTableAction::DropColumn("column".into()),
        }
    );
}

#[test]
fn drop_index_supports_existence_flag_and_optional_table_scope() {
    for (sql, table, if_exists) in [
        ("DROP INDEX idx", None, false),
        ("DROP INDEX IF EXISTS idx;", None, true),
        ("DROP INDEX idx ON users", Some("users"), false),
        ("DROP INDEX IF EXISTS idx ON users;", Some("users"), true),
    ] {
        assert_eq!(
            statement(sql),
            Statement::DropIndex {
                name: "idx".into(),
                table: table.map(str::to_string),
                if_exists,
            }
        );
    }
    assert_eq!(
        statement("DROP INDEX \"index\" ON \"table\""),
        Statement::DropIndex {
            name: "index".into(),
            table: Some("table".into()),
            if_exists: false,
        }
    );
    assert_eq!(
        statement("DROP TABLE IF EXISTS users"),
        Statement::DropTable {
            name: "users".into(),
            if_exists: true
        }
    );
}

#[test]
fn schema_actions_are_separated_statements_not_comma_lists() {
    let statements = parse_statements(
        "ALTER TABLE t ADD a INTEGER; ALTER TABLE t RENAME a TO b; DROP INDEX IF EXISTS idx ON t;",
    )
    .unwrap();
    assert_eq!(statements.len(), 3);
    for sql in [
        "ALTER",
        "ALTER INDEX idx RENAME TO other",
        "ALTER TABLE",
        "ALTER TABLE t",
        "ALTER TABLE t RENAME",
        "ALTER TABLE t RENAME TO",
        "ALTER TABLE t RENAME COLUMN a b",
        "ALTER TABLE t RENAME COLUMN a TO",
        "ALTER TABLE t RENAME a TO b CASCADE",
        "ALTER TABLE t ADD",
        "ALTER TABLE t ADD COLUMN",
        "ALTER TABLE t ADD a",
        "ALTER TABLE t ADD a INTEGER, ADD b TEXT",
        "ALTER TABLE t ADD a INTEGER ADD b TEXT",
        "ALTER TABLE t ADD COLUMN IF NOT EXISTS a INTEGER",
        "ALTER TABLE t ADD a INTEGER DEFAULT b",
        "ALTER TABLE t DROP",
        "ALTER TABLE t DROP COLUMN",
        "ALTER TABLE t DROP COLUMN IF EXISTS a",
        "ALTER TABLE t DROP a CASCADE",
        "ALTER TABLE t DROP a, b",
        "ALTER TABLE t ALTER COLUMN a TEXT",
        "DROP",
        "DROP VIEW",
        "DROP INDEX",
        "DROP INDEX IF idx",
        "DROP INDEX IF EXISTS",
        "DROP INDEX idx ON",
        "DROP INDEX idx CASCADE",
        "DROP INDEX idx ON t ON u",
        "DROP TABLE t ON u",
    ] {
        assert!(
            parse_statements(sql).is_err(),
            "accepted unsupported or incomplete SQL: {sql}"
        );
    }
}

#[test]
fn schema_keywords_remain_contextual_for_existing_identifiers() {
    assert!(parse_statements(
        "CREATE TABLE rename (add INTEGER, column INTEGER, alter INTEGER, to INTEGER); \
         SELECT add, column, alter, to FROM rename; \
         ALTER TABLE rename RENAME COLUMN add TO renamed;",
    )
    .is_ok());
    for sql in [
        "ALTER TABLE \"\" ADD x INT",
        "ALTER TABLE t RENAME COLUMN \"\" TO x",
        "ALTER TABLE t ADD COLUMN \"\" INT",
        "ALTER TABLE t DROP COLUMN \"\"",
        "DROP INDEX \"\"",
    ] {
        assert!(
            parse_statements(sql).is_err(),
            "accepted empty identifier: {sql}"
        );
    }
}
