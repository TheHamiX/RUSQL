use rusql::{MemoryDatabase as Database, QueryResult, Value};
fn rows(db: &mut Database, sql: &str) -> Vec<Vec<Value>> {
    let QueryResult::Select { rows, .. } = db.execute_sql(sql).unwrap().pop().unwrap() else {
        panic!("expected query")
    };
    rows
}
#[test]
fn composite_keys_enforce_every_component_and_unique_allows_nulls() {
    let mut db = Database::new();
    db.execute_sql("CREATE TABLE t (a INT, b INT, c TEXT, PRIMARY KEY (a,b), UNIQUE (b,c)); INSERT INTO t VALUES (1,2,'x'),(2,2,NULL),(3,2,NULL)").unwrap();
    for sql in [
        "INSERT INTO t VALUES (1,2,'y')",
        "INSERT INTO t VALUES (NULL,3,'z')",
        "INSERT INTO t VALUES (4,2,'x')",
        "UPDATE t SET a=1 WHERE a=2",
    ] {
        assert!(db.execute_sql(sql).is_err(), "{sql}");
    }
    assert_eq!(
        rows(&mut db, "SELECT COUNT(*) FROM t"),
        vec![vec![Value::Integer(3)]]
    );
}
#[test]
fn checks_validate_empty_schema_and_accept_unknown() {
    let mut db = Database::new();
    db.execute_sql("CREATE TABLE t (n INT CHECK (n > 0), label TEXT, CONSTRAINT label_ok CHECK (label IS NULL OR LENGTH(label) > 1)); INSERT INTO t VALUES (NULL,NULL),(1,'ok')").unwrap();
    for sql in [
        "INSERT INTO t VALUES (0,NULL)",
        "UPDATE t SET label='x'",
        "CREATE TABLE bad (n INT, CHECK (missing > 0))",
        "CREATE TABLE bad (n INT, CHECK (COUNT(*) > 0))",
        "CREATE TABLE bad (n INT, CHECK (? > 0))",
    ] {
        assert!(db.execute_sql(sql).is_err(), "{sql}");
    }
    assert_eq!(
        rows(&mut db, "SELECT COUNT(*) FROM t"),
        vec![vec![Value::Integer(2)]]
    );
}
#[test]
fn foreign_keys_are_immediate_composite_and_any_null_is_exempt() {
    let mut db = Database::new();
    db.execute_sql("CREATE TABLE p (a INT, b INT, PRIMARY KEY(a,b)); CREATE TABLE c (x INT, y INT, FOREIGN KEY(x,y) REFERENCES p(a,b)); INSERT INTO p VALUES (1,2); INSERT INTO c VALUES (1,2),(NULL,99),(99,NULL)").unwrap();
    for sql in [
        "INSERT INTO c VALUES (1,3)",
        "UPDATE c SET x=9 WHERE x=1",
        "DELETE FROM p",
        "UPDATE p SET a=9",
    ] {
        assert!(db.execute_sql(sql).is_err(), "{sql}");
    }
    assert_eq!(
        rows(&mut db, "SELECT * FROM p"),
        vec![vec![Value::Integer(1), Value::Integer(2)]]
    );
}
#[test]
fn foreign_keys_require_a_matching_parent_key_and_width() {
    let mut db = Database::new();
    db.execute_sql("CREATE TABLE p (a INT,b INT,UNIQUE(a,b))")
        .unwrap();
    for sql in [
        "CREATE TABLE bad(x INT REFERENCES p(a))",
        "CREATE TABLE bad(x INT,FOREIGN KEY(x) REFERENCES p(a,b))",
        "CREATE TABLE bad(x INT,FOREIGN KEY(missing) REFERENCES p(a))",
    ] {
        assert!(db.execute_sql(sql).is_err(), "{sql}");
    }
    db.execute_sql("CREATE TABLE later (id INT REFERENCES absent(id))")
        .unwrap();
    assert!(db.execute_sql("INSERT INTO later VALUES(1)").is_err());
    db.execute_sql("CREATE TABLE absent(id INT PRIMARY KEY); INSERT INTO absent VALUES(1); INSERT INTO later VALUES(1)").unwrap();
}
#[test]
fn update_and_delete_cascade_across_multiple_tables() {
    let mut db = Database::new();
    db.execute_sql("CREATE TABLE p(id INT PRIMARY KEY); CREATE TABLE c(id INT PRIMARY KEY REFERENCES p(id) ON DELETE CASCADE ON UPDATE CASCADE); CREATE TABLE g(id INT REFERENCES c(id) ON DELETE CASCADE ON UPDATE CASCADE); INSERT INTO p VALUES(1); INSERT INTO c VALUES(1); INSERT INTO g VALUES(1); UPDATE p SET id=2").unwrap();
    assert_eq!(
        rows(&mut db, "SELECT id FROM g"),
        vec![vec![Value::Integer(2)]]
    );
    db.execute_sql("DELETE FROM p").unwrap();
    assert!(rows(&mut db, "SELECT * FROM c UNION ALL SELECT * FROM g").is_empty());
}
#[test]
fn set_null_and_set_default_actions_revalidate_constraints() {
    let mut db = Database::new();
    db.execute_sql("CREATE TABLE p(id INT PRIMARY KEY); INSERT INTO p VALUES(0),(1); CREATE TABLE c(n INT REFERENCES p(id) ON DELETE SET NULL ON UPDATE SET NULL); CREATE TABLE d(n INT DEFAULT 0 REFERENCES p(id) ON DELETE SET DEFAULT ON UPDATE SET DEFAULT); INSERT INTO c VALUES(1); INSERT INTO d VALUES(1); UPDATE p SET id=2 WHERE id=1").unwrap();
    assert_eq!(rows(&mut db, "SELECT n FROM c"), vec![vec![Value::Null]]);
    assert_eq!(
        rows(&mut db, "SELECT n FROM d"),
        vec![vec![Value::Integer(0)]]
    );
    assert!(db.execute_sql("DELETE FROM p WHERE id=0").is_err());
    db.execute_sql("CREATE TABLE r(n INT NOT NULL REFERENCES p(id) ON DELETE SET NULL); INSERT INTO r VALUES(2)").unwrap();
    assert!(db.execute_sql("DELETE FROM p WHERE id=2").is_err());
}
#[test]
fn self_reference_and_multiline_cascade_are_atomic() {
    let mut db = Database::new();
    db.execute_sql("CREATE TABLE tree(id INT PRIMARY KEY,parent INT REFERENCES tree(id) ON DELETE CASCADE); INSERT INTO tree VALUES(1,NULL),(2,1),(3,2); DELETE FROM tree WHERE id=1").unwrap();
    assert!(rows(&mut db, "SELECT * FROM tree").is_empty());
    assert!(db
        .execute_atomic("INSERT INTO tree VALUES(1,NULL); INSERT INTO tree VALUES(2,9)")
        .is_err());
    assert!(rows(&mut db, "SELECT * FROM tree").is_empty());
}
#[test]
fn schema_evolution_preserves_and_protects_dependencies() {
    let mut db = Database::new();
    db.execute_sql("CREATE TABLE p(id INT, CHECK(id>0), PRIMARY KEY(id)); CREATE TABLE c(n INT REFERENCES p(id)); INSERT INTO p VALUES(1); INSERT INTO c VALUES(1); ALTER TABLE p RENAME TO parent; ALTER TABLE parent RENAME COLUMN id TO parent_key").unwrap();
    assert!(db.execute_sql("INSERT INTO c VALUES(2)").is_err());
    for sql in [
        "ALTER TABLE parent DROP COLUMN parent_key",
        "DROP TABLE parent",
        "ALTER TABLE c DROP COLUMN n",
    ] {
        assert!(db.execute_sql(sql).is_err(), "{sql}");
    }
    db.execute_sql("ALTER TABLE c ADD COLUMN extra INT DEFAULT 1 CHECK(extra>0)")
        .unwrap();
    assert!(db.execute_sql("UPDATE c SET extra=0").is_err());
    assert!(db
        .execute_sql("ALTER TABLE c ADD CONSTRAINT positive CHECK(n>2)")
        .is_err());
    assert_eq!(
        rows(&mut db, "SELECT * FROM c"),
        vec![vec![Value::Integer(1), Value::Integer(1)]]
    );
}
#[test]
fn named_constraints_reject_duplicates_and_can_be_dropped() {
    let mut db = Database::new();
    assert!(db
        .execute_sql("CREATE TABLE bad(n INT,CONSTRAINT x CHECK(n>0),CONSTRAINT X UNIQUE(n))")
        .is_err());
    db.execute_sql("CREATE TABLE t(n INT,CONSTRAINT positive CHECK(n>0)); ALTER TABLE t DROP CONSTRAINT positive; INSERT INTO t VALUES(-1)").unwrap();
    assert_eq!(
        rows(&mut db, "SELECT n FROM t"),
        vec![vec![Value::Integer(-1)]]
    );
}
#[test]
fn constraints_survive_raw_storage_schema_and_dump_roundtrips() {
    let mut db = Database::new();
    db.execute_sql("CREATE TABLE z_parent(a INT,b INT,PRIMARY KEY(a,b)); CREATE TABLE a_child(x INT,y INT,CONSTRAINT linked FOREIGN KEY(x,y) REFERENCES z_parent(a,b) ON UPDATE CASCADE ON DELETE RESTRICT,CHECK(x>0)); INSERT INTO z_parent VALUES(1,2); INSERT INTO a_child VALUES(1,2)").unwrap();
    let dump = db.dump_sql().unwrap();
    let mut restored = Database::new();
    restored.restore_sql(&dump).unwrap();
    assert!(restored.execute_sql("DELETE FROM z_parent").is_err());
    assert!(restored
        .execute_sql("INSERT INTO a_child VALUES(0,NULL)")
        .is_err());
    restored.execute_sql("UPDATE z_parent SET a=3").unwrap();
    assert_eq!(
        rows(&mut restored, "SELECT x FROM a_child"),
        vec![vec![Value::Integer(3)]]
    );
    let mut schema = Database::new();
    schema.execute_sql(&db.schema_text()).unwrap();
    assert!(schema
        .execute_sql("INSERT INTO a_child VALUES(2,2)")
        .is_err());
}
#[test]
fn low_level_execution_publishes_no_failed_constraint_mutations() {
    let mut cat = rusql::catalog::Catalog::default();
    for stmt in
        rusql::parser::parse_statements("CREATE TABLE t(n INT,CHECK(n>0)); INSERT INTO t VALUES(1)")
            .unwrap()
    {
        rusql::exec::execute_stmt(&mut cat, stmt).unwrap();
    }
    let before = cat.to_storage_string();
    let bad = rusql::parser::parse_statements("UPDATE t SET n=0")
        .unwrap()
        .pop()
        .unwrap();
    assert!(rusql::exec::execute_stmt(&mut cat, bad).is_err());
    assert_eq!(cat.to_storage_string(), before);
    let decoded = rusql::catalog::Catalog::from_storage_string(&before).unwrap();
    assert_eq!(decoded.to_storage_string(), before);
}

#[test]
fn adding_first_foreign_key_validates_existing_rows_atomically() {
    let mut db = Database::new();
    db.execute_sql(
        "CREATE TABLE p(id INT PRIMARY KEY); CREATE TABLE c(id INT); INSERT INTO c VALUES(7)",
    )
    .unwrap();
    assert!(db
        .execute_sql("ALTER TABLE c ADD CONSTRAINT fk FOREIGN KEY(id) REFERENCES p(id)")
        .is_err());
    db.execute_sql("INSERT INTO c VALUES(8)").unwrap();
    assert_eq!(
        rows(&mut db, "SELECT COUNT(*) FROM c"),
        vec![vec![Value::Integer(2)]]
    );
    db.execute_sql("INSERT INTO p VALUES(7),(8); ALTER TABLE c ADD CONSTRAINT fk FOREIGN KEY(id) REFERENCES p(id)").unwrap();
    assert!(db.execute_sql("INSERT INTO c VALUES(9)").is_err());
}
#[test]
fn deferred_atomic_batches_validate_final_references_but_transactions_are_immediate() {
    let mut db = Database::new();
    db.execute_sql("CREATE TABLE a(id INT PRIMARY KEY,b INT REFERENCES b(id)); CREATE TABLE b(id INT PRIMARY KEY,a INT REFERENCES a(id))").unwrap();
    db.execute_atomic("INSERT INTO a VALUES(1,2); INSERT INTO b VALUES(2,1)")
        .unwrap();
    let dump = db.dump_sql().unwrap();
    let mut restored = Database::new();
    restored.restore_sql(&dump).unwrap();
    assert_eq!(
        rows(&mut restored, "SELECT id FROM a"),
        vec![vec![Value::Integer(1)]]
    );
    db.begin().unwrap();
    assert!(db.execute_sql("INSERT INTO a VALUES(3,4)").is_err());
    db.execute_sql("INSERT INTO a VALUES(3,NULL)").unwrap();
    db.rollback().unwrap();
    assert!(db.execute_atomic("INSERT INTO a VALUES(3,4)").is_err());
    assert_eq!(
        rows(&mut db, "SELECT COUNT(*) FROM a"),
        vec![vec![Value::Integer(1)]]
    );
}
#[test]
fn update_cascades_use_original_rows_when_parent_keys_swap() {
    let mut db = Database::new();
    db.execute_sql("CREATE TABLE p(id INT PRIMARY KEY); CREATE TABLE c(label TEXT,n INT REFERENCES p(id) ON UPDATE CASCADE); INSERT INTO p VALUES(1),(2); INSERT INTO c VALUES('first',1),('second',2); UPDATE p SET id=3-id").unwrap();
    assert_eq!(
        rows(&mut db, "SELECT n FROM c ORDER BY label"),
        vec![vec![Value::Integer(2)], vec![Value::Integer(1)]]
    );
}
#[test]
fn failed_cascaded_check_rolls_back_every_table() {
    let mut db = Database::new();
    db.execute_sql("CREATE TABLE p(id INT PRIMARY KEY); CREATE TABLE c(n INT CHECK(n<3) REFERENCES p(id) ON UPDATE CASCADE); INSERT INTO p VALUES(1); INSERT INTO c VALUES(1)").unwrap();
    assert!(db.execute_sql("UPDATE p SET id=3").is_err());
    assert_eq!(
        rows(&mut db, "SELECT id FROM p UNION ALL SELECT n FROM c"),
        vec![vec![Value::Integer(1)], vec![Value::Integer(1)]]
    );
}
#[test]
fn cascade_depth_is_bounded_and_failure_keeps_all_rows() {
    let mut db = Database::new();
    db.execute_sql(
        "CREATE TABLE t(id INT PRIMARY KEY,parent INT REFERENCES t(id) ON DELETE CASCADE)",
    )
    .unwrap();
    let mut sql = "INSERT INTO t VALUES(0,NULL)".to_string();
    for id in 1..70 {
        sql.push_str(&format!(",({id},{})", id - 1));
    }
    db.execute_sql(&sql).unwrap();
    let error = db
        .execute_sql("DELETE FROM t WHERE id=0")
        .unwrap_err()
        .to_string();
    assert!(
        error.contains("cascade") && error.contains("limit"),
        "{error}"
    );
    assert_eq!(
        rows(&mut db, "SELECT COUNT(*) FROM t"),
        vec![vec![Value::Integer(70)]]
    );
}
#[test]
fn storage_revalidates_check_and_foreign_key_rows_and_rejects_commands() {
    let mut cat = rusql::catalog::Catalog::default();
    for statement in
        rusql::parser::parse_statements("CREATE TABLE t(n INT,CHECK(n>0)); INSERT INTO t VALUES(1)")
            .unwrap()
    {
        rusql::exec::execute_stmt(&mut cat, statement).unwrap();
    }
    let raw = cat.to_storage_string();
    assert!(
        rusql::catalog::Catalog::from_storage_string(&raw.replace("ROW\ti1\n", "ROW\ti0\n"))
            .is_err()
    );
    let evil = Value::Text("CHECK (n>0)); DROP TABLE t; CREATE TABLE other(x INT".into()).encode();
    let modified = raw
        .lines()
        .map(|line| {
            if line.starts_with("CONS\t") {
                format!("CONS\t{evil}")
            } else {
                line.into()
            }
        })
        .collect::<Vec<String>>()
        .join("\n");
    assert!(rusql::catalog::Catalog::from_storage_string(&modified).is_err());
}
#[test]
fn file_reopen_retains_named_constraints_and_cascade_actions() {
    let dir = std::env::temp_dir().join(format!("rusql_constraints_{}", std::process::id()));
    std::fs::create_dir(&dir).unwrap();
    let path = dir.join("db");
    {
        let mut db = Database::open(&path).unwrap();
        db.execute_sql("CREATE TABLE p(id INT PRIMARY KEY); CREATE TABLE c(n INT,CONSTRAINT valid CHECK(n>0),FOREIGN KEY(n) REFERENCES p(id) ON DELETE CASCADE); INSERT INTO p VALUES(1); INSERT INTO c VALUES(1)").unwrap();
    }
    {
        let mut db = Database::open(&path).unwrap();
        assert!(db.execute_sql("INSERT INTO c VALUES(0)").is_err());
        db.execute_sql("DELETE FROM p").unwrap();
        assert!(rows(&mut db, "SELECT * FROM c").is_empty());
    }
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn checks_replay_scalar_expression_forms_exactly() {
    let mut db = Database::new();
    db.execute_sql("CREATE TABLE t(a INT,b TEXT, CHECK(CASE WHEN a IS NULL THEN TRUE ELSE (a BETWEEN 1 AND 5) AND a IN (1,2,3,4,5) AND NOT (b LIKE 'bad%') AND CAST(a AS REAL)>0 END), CHECK(COALESCE(LENGTH(b),2)>=2)); INSERT INTO t VALUES(2,'ok'),(NULL,NULL)").unwrap();
    let schema = db.schema_text();
    let mut copy = Database::new();
    copy.execute_sql(&schema).unwrap();
    copy.execute_sql("INSERT INTO t VALUES(2,'ok'),(NULL,NULL)")
        .unwrap();
    assert!(copy.execute_sql("INSERT INTO t VALUES(6,'ok')").is_err());
    assert!(copy.execute_sql("INSERT INTO t VALUES(1,'badly')").is_err());
}
#[test]
fn quoted_constraint_names_and_qualified_checks_follow_renames() {
    let mut db = Database::new();
    db.execute_sql("CREATE TABLE \"semi;table\"(\"odd column\" INT,CONSTRAINT \"semi;check\" CHECK(\"semi;table\".\"odd column\">0)); ALTER TABLE \"semi;table\" RENAME COLUMN \"odd column\" TO renamed; ALTER TABLE \"semi;table\" RENAME TO new_table").unwrap();
    assert!(db.execute_sql("INSERT INTO new_table VALUES(0)").is_err());
    db.execute_sql("INSERT INTO new_table VALUES(1)").unwrap();
    let dump = db.dump_sql().unwrap();
    let mut copy = Database::new();
    copy.restore_sql(&dump).unwrap();
    assert!(copy.execute_sql("INSERT INTO new_table VALUES(0)").is_err());
}
#[test]
fn referenced_unique_indexes_cannot_be_dropped_or_repurposed() {
    let mut db = Database::new();
    db.execute_sql("CREATE TABLE p(id INT); CREATE UNIQUE INDEX parent_key ON p(id); CREATE TABLE c(id INT REFERENCES p(id))").unwrap();
    assert!(db.execute_sql("DROP INDEX parent_key ON p").is_err());
    db.execute_sql("DROP TABLE c; DROP INDEX parent_key ON p")
        .unwrap();
}

#[test]
fn check_and_foreign_key_validation_obey_execution_work_bounds() {
    let mut db = Database::new();
    db.execute_sql("CREATE TABLE t(n INT,CHECK(n>0)); INSERT INTO t VALUES(1),(2),(3)")
        .unwrap();
    db.set_execution_limits(rusql::ExecutionLimits {
        max_work_steps: 3,
        ..Default::default()
    });
    assert!(db.execute_sql("INSERT INTO t VALUES(4)").is_err());
    db.set_execution_limits(Default::default());
    assert_eq!(
        rows(&mut db, "SELECT COUNT(*) FROM t"),
        vec![vec![Value::Integer(3)]]
    );
}

#[test]
fn schema_and_dump_replay_foreign_keys_to_later_custom_unique_indexes() {
    let mut db = Database::new();
    db.execute_sql("CREATE TABLE z_parent(id INT); CREATE UNIQUE INDEX custom ON z_parent(id); CREATE TABLE a_child(n INT REFERENCES z_parent(id)); INSERT INTO z_parent VALUES(1); INSERT INTO a_child VALUES(1)").unwrap();
    let mut schema = Database::new();
    schema.execute_sql(&db.schema_text()).unwrap();
    let mut copy = Database::new();
    copy.restore_sql(&db.dump_sql().unwrap()).unwrap();
    assert!(copy.execute_sql("DELETE FROM z_parent").is_err());
    assert!(schema.execute_sql("INSERT INTO a_child VALUES(2)").is_err());
}

#[test]
fn omitted_parent_columns_resolve_the_complete_primary_key() {
    let mut db = Database::new();
    db.execute_sql("CREATE TABLE p(a INT,b INT,PRIMARY KEY(a,b)); CREATE TABLE c(x INT,y INT,FOREIGN KEY(x,y) REFERENCES p); INSERT INTO p VALUES(1,2); INSERT INTO c VALUES(1,2)").unwrap();
    assert!(db
        .execute_sql("CREATE TABLE wrong(x INT REFERENCES p)")
        .is_err());
    assert!(db.execute_sql("INSERT INTO c VALUES(1,3)").is_err());
    let mut copy = Database::new();
    copy.restore_sql(&db.dump_sql().unwrap()).unwrap();
    assert!(copy.execute_sql("INSERT INTO c VALUES(1,3)").is_err());
}
#[test]
fn set_null_delete_clears_all_composite_child_columns() {
    let mut db = Database::new();
    db.execute_sql("CREATE TABLE p(a INT,b INT,PRIMARY KEY(a,b)); CREATE TABLE c(x INT,y INT,FOREIGN KEY(x,y) REFERENCES p ON DELETE SET NULL); INSERT INTO p VALUES(1,2); INSERT INTO c VALUES(1,2); DELETE FROM p").unwrap();
    assert_eq!(
        rows(&mut db, "SELECT * FROM c"),
        vec![vec![Value::Null, Value::Null]]
    );
}
#[test]
fn no_action_can_be_repaired_inside_atomic_batch_but_restrict_is_immediate() {
    let mut db = Database::new();
    db.execute_sql("CREATE TABLE p(id INT PRIMARY KEY); CREATE TABLE c(id INT REFERENCES p(id) ON DELETE NO ACTION); INSERT INTO p VALUES(1); INSERT INTO c VALUES(1)").unwrap();
    db.execute_atomic("DELETE FROM p; INSERT INTO p VALUES(1)")
        .unwrap();
    db.execute_sql(
        "CREATE TABLE r(id INT REFERENCES p(id) ON DELETE RESTRICT); INSERT INTO r VALUES(1)",
    )
    .unwrap();
    assert!(db
        .execute_atomic("DELETE FROM p; INSERT INTO p VALUES(1)")
        .is_err());
    assert_eq!(
        rows(&mut db, "SELECT id FROM p"),
        vec![vec![Value::Integer(1)]]
    );
}

#[test]
fn cascade_finishing_at_the_depth_boundary_succeeds() {
    let mut db = Database::new();
    db.execute_sql(
        "CREATE TABLE t(id INT PRIMARY KEY,parent INT REFERENCES t(id) ON DELETE CASCADE)",
    )
    .unwrap();
    let mut sql = "INSERT INTO t VALUES(0,NULL)".to_string();
    for id in 1..64 {
        sql.push_str(&format!(",({id},{})", id - 1));
    }
    db.execute_sql(&sql).unwrap();
    db.execute_sql("DELETE FROM t WHERE id=0").unwrap();
    assert!(rows(&mut db, "SELECT * FROM t").is_empty());
}
