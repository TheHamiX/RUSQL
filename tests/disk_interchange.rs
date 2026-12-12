#![cfg(unix)]

use rusql::v2::disk::Database;
use rusql::{QueryResult, Value};
use std::io::{self, Read, Write};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

struct Temp(PathBuf);
impl Temp {
    fn new() -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let path = std::env::temp_dir().join(format!(
            "rusql-disk-interchange-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&path).unwrap();
        Self(path)
    }
    fn open(&self, name: &str) -> Database {
        Database::open(self.0.join(name)).unwrap()
    }
}
impl Drop for Temp {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}
fn rows(db: &mut Database, sql: &str) -> Vec<Vec<String>> {
    let QueryResult::Select { rows, .. } = db.execute_sql(sql).unwrap().remove(0) else {
        panic!()
    };
    rows.iter()
        .map(|r| r.iter().map(Value::encode).collect())
        .collect()
}
fn csv(db: &Database, table: &str) -> Vec<u8> {
    let mut output = Vec::new();
    db.export_csv(table, &mut output).unwrap();
    output
}
fn dump(db: &Database) -> Vec<u8> {
    let mut output = Vec::new();
    db.dump_sql(&mut output).unwrap();
    output
}

// Force quoting, UTF-8, CRLF and SQL delimiters to span every read boundary.
struct Bytewise<R>(R);
impl<R: Read> Read for Bytewise<R> {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        let len = out.len().min(1);
        self.0.read(&mut out[..len])
    }
}

#[test]
fn csv_stream_roundtrips_typed_values_defaults_and_header_order() {
    let temp = Temp::new();
    let mut db = temp.open("db");
    db.execute_sql("CREATE TABLE t(id INT PRIMARY KEY,note TEXT, b BLOB DEFAULT X'00FF',r REAL,ok BOOL DEFAULT TRUE)").unwrap();
    let input = "NOTE,ID,r\r\n\"سلام,\"\"a\"\"\nline\",1,-0.0\r\n\\N,2,5e-324\r\n\"\\N\",3,NaN\r\n\"\",4,inf";
    assert_eq!(db.import_csv("T", Bytewise(input.as_bytes())).unwrap(), 4);
    let before = rows(&mut db, "SELECT * FROM t ORDER BY id");
    assert_eq!(before[0][2], Value::Blob(vec![0, 255]).encode());
    assert_eq!(before[1][1], Value::Null.encode());
    assert_eq!(before[2][1], Value::Text("\\N".into()).encode());
    assert_eq!(before[3][1], Value::Text("".into()).encode());
    let encoded = csv(&db, "t");
    db.execute_sql("DELETE FROM t").unwrap();
    db.import_csv("t", Bytewise(encoded.as_slice())).unwrap();
    assert_eq!(rows(&mut db, "SELECT * FROM t ORDER BY id"), before);
    db.checkpoint().unwrap();
    drop(db);
    assert_eq!(csv(&temp.open("db"), "t"), encoded);
}

#[test]
fn late_csv_errors_preserve_private_work_ids_and_committed_snapshot() {
    let temp = Temp::new();
    let mut db = temp.open("db");
    db.execute_sql("CREATE TABLE t(id INT PRIMARY KEY,b BLOB); INSERT INTO t VALUES(1,X'00')")
        .unwrap();
    let committed = db.snapshot().unwrap();
    db.begin().unwrap();
    db.execute_sql("INSERT INTO t VALUES(2,X'')").unwrap();
    let before = csv(&db, "t");
    let ids = db.snapshot().unwrap().row_ids("t").unwrap();
    for bad in [
        "id,b\n3,X'FF'\n4,X'GG'",
        "id,b\n3,X'FF'\n4,\"unfinished",
        "id,b\n3,X'FF'\n1,X''",
        "id,b\n3,X'FF'\n4,a\"b",
        "id,b\n3,X'FF'\n4,\"closed\"x",
        "id,b\n3,X'FF'\n4,X''\r",
    ] {
        assert!(
            db.import_csv("t", Bytewise(bad.as_bytes())).is_err(),
            "{bad}"
        );
        assert_eq!(csv(&db, "t"), before);
        assert_eq!(db.snapshot().unwrap().row_ids("t").unwrap(), ids);
        assert!(db.in_transaction());
    }
    assert_eq!(db.import_csv("t", "id\n".as_bytes()).unwrap(), 0);
    db.rollback().unwrap();
    let mut output = Vec::new();
    committed.export_csv("t", &mut output).unwrap();
    assert_eq!(csv(&db, "t"), output);
}

#[test]
fn sql_dump_roundtrips_schema_indexes_cycles_and_exact_row_types() {
    let temp = Temp::new();
    let mut source = temp.open("source");
    source.execute_atomic("CREATE TABLE a(id INT PRIMARY KEY,b INT REFERENCES z(id) ON DELETE CASCADE); CREATE TABLE z(id INT PRIMARY KEY,a INT REFERENCES a(id)); INSERT INTO a VALUES(1,2); INSERT INTO z VALUES(2,1)").unwrap();
    source.execute_sql("CREATE TABLE \"strange;table\"(id INT PRIMARY KEY,\"q\"\"uote\" TEXT DEFAULT 'it''s default',b BLOB DEFAULT X'00FF',r REAL,flag BOOL,CHECK(id<>0)); CREATE UNIQUE INDEX custom_id ON \"strange;table\"(id); DROP INDEX \"strange;table_id_uniq\"; CREATE INDEX idx ON \"strange;table\"(b,flag); CREATE TABLE empty(n INT); INSERT INTO \"strange;table\" VALUES(-9223372036854775808,'a''b;--\nسلام\r\n',X'00FF80',-0.0,TRUE),(2,NULL,X'','NaN',FALSE),(3,'\\N',NULL,'inf',NULL),(4,'',X'AB','-inf',TRUE)").unwrap();
    let expected = rows(&mut source, "SELECT * FROM \"strange;table\"");
    let encoded = dump(&source);
    let mut restored = temp.open("restored");
    restored.restore_sql(Bytewise(encoded.as_slice())).unwrap();
    assert_eq!(dump(&restored), encoded);
    assert_eq!(
        rows(&mut restored, "SELECT * FROM \"strange;table\""),
        expected
    );
    restored
        .execute_sql("INSERT INTO \"strange;table\"(id) VALUES(5)")
        .unwrap();
    assert!(restored
        .execute_sql("INSERT INTO \"strange;table\"(id) VALUES(0)")
        .is_err());
    assert!(restored.execute_sql("DROP INDEX custom_id").is_err());
    assert!(restored.execute_sql("DELETE FROM a").is_err()); // z still references a
}

#[test]
fn restore_late_failure_rolls_back_schema_rows_and_preserves_active_transaction() {
    let temp = Temp::new();
    let mut db = temp.open("db");
    db.execute_sql("CREATE TABLE t(id INT PRIMARY KEY); INSERT INTO t VALUES(1)")
        .unwrap();
    for active in [false, true] {
        if active {
            db.begin().unwrap();
            db.execute_sql("INSERT INTO t VALUES(2)").unwrap();
        }
        let before = dump(&db);
        let ids = db.snapshot().unwrap().row_ids("t").unwrap();
        for bad in ["CREATE TABLE transient(n INT); INSERT INTO t VALUES(3); INSERT INTO t VALUES(1)","INSERT INTO t VALUES(3); SELECT 'unfinished", "INSERT INTO t VALUES(3); /* unterminated", "INSERT INTO t VALUES(3); BEGIN", "INSERT INTO t VALUES(3); SELECT ?", "INSERT INTO t VALUES(3); CREATE TABLE child(n INT REFERENCES t(id)); INSERT INTO child VALUES(999)"] {
            assert!(db.restore_sql(Bytewise(bad.as_bytes())).is_err(),"{bad}");
            assert_eq!(dump(&db),before); assert_eq!(db.snapshot().unwrap().row_ids("t").unwrap(),ids); assert_eq!(db.in_transaction(),active);
        }
        if active {
            db.rollback().unwrap();
        }
    }
    db.restore_sql(Bytewise(
        "/* ; /* nested ; */ */ INSERT INTO t VALUES(3); -- ;\nINSERT INTO t VALUES(4)".as_bytes(),
    ))
    .unwrap();
    assert_eq!(
        rows(&mut db, "SELECT count(*) FROM t"),
        vec![vec![Value::Integer(3).encode()]]
    );
}

struct BrokenRead {
    data: &'static [u8],
    failed: bool,
}
impl Read for BrokenRead {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        if !self.data.is_empty() {
            let n = out.len().min(self.data.len());
            out[..n].copy_from_slice(&self.data[..n]);
            self.data = &self.data[n..];
            return Ok(n);
        }
        self.failed = true;
        Err(io::Error::other("injected read failure"))
    }
}
struct BrokenWrite;
impl Write for BrokenWrite {
    fn write(&mut self, _: &[u8]) -> io::Result<usize> {
        Err(io::Error::other("injected write failure"))
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}
#[test]
fn stream_io_failures_roll_back_imports_and_propagate_export_failures() {
    let temp = Temp::new();
    let mut db = temp.open("db");
    db.execute_sql("CREATE TABLE t(id INT PRIMARY KEY)")
        .unwrap();
    assert!(db
        .import_csv(
            "t",
            BrokenRead {
                data: b"id\n1\n2\n",
                failed: false
            }
        )
        .unwrap_err()
        .to_string()
        .contains("injected read"));
    assert!(rows(&mut db, "SELECT * FROM t").is_empty());
    assert!(db
        .restore_sql(BrokenRead {
            data: b"INSERT INTO t VALUES(1); INSERT INTO t VALUES(2);",
            failed: false
        })
        .unwrap_err()
        .to_string()
        .contains("injected read"));
    assert!(rows(&mut db, "SELECT * FROM t").is_empty());
    assert!(db.export_csv("t", BrokenWrite).is_err());
    assert!(db.dump_sql(BrokenWrite).is_err());
    assert!(!db.in_transaction());
    db.execute_sql("INSERT INTO t VALUES(9)").unwrap();
}

#[test]
fn bounded_record_and_statement_limits_allow_larger_total_streams() {
    let temp = Temp::new();
    let mut options = Database::default_options();
    options.limits.max_sql_bytes = 64;
    let mut db = Database::open_with_options(temp.0.join("db"), options).unwrap();
    db.execute_sql("CREATE TABLE t(n INT,note TEXT)").unwrap();
    let input = std::io::Cursor::new(b"n,note\n".as_slice()).chain(std::io::repeat(b'1').take(65));
    assert!(db.import_csv("t", input).is_err());
    assert!(rows(&mut db, "SELECT * FROM t").is_empty());
    let input = std::io::Cursor::new(b"n,note\n".as_slice())
        .chain(std::io::Cursor::new("1,x\n".repeat(50)));
    assert_eq!(db.import_csv("t", input).unwrap(), 50);
    let before = dump(&db);
    assert!(db.restore_sql("INSERT INTO t VALUES(2,'ok'); SELECT 'xxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxx'".as_bytes()).is_err());
    assert_eq!(dump(&db), before);
    db.restore_sql("INSERT INTO t VALUES(3,'a');".repeat(50).as_bytes())
        .unwrap();
    assert_eq!(
        rows(&mut db, "SELECT count(*) FROM t"),
        vec![vec![Value::Integer(100).encode()]]
    );
    assert_eq!(db.snapshot().unwrap().resident_row_count(), 0);
}

#[test]
fn csv_header_and_null_blob_validation_errors_are_atomic() {
    let temp = Temp::new();
    let mut db = temp.open("db");
    db.execute_sql("CREATE TABLE t(id INT PRIMARY KEY,b BLOB,note TEXT NOT NULL DEFAULT 'd')")
        .unwrap();
    for bad in [
        "",
        "\n",
        "id,ID\n1,2",
        "missing\n1",
        "id,b\n1",
        "id,b\n1,X'0'",
        "id,b\n1,X'é'",
        "id,b\n1,\"\\N\"",
        "id,b,note\n1,X'',\\N",
        "id,b\n1,X''\n2,00",
        "id,b\n1,X''\n2,\"X'00'\" trailing",
    ] {
        assert!(
            db.import_csv("t", Bytewise(bad.as_bytes())).is_err(),
            "{bad}"
        );
        assert!(rows(&mut db, "SELECT * FROM t").is_empty());
    }
    assert_eq!(
        db.import_csv("t", b"id,b\n1,X''\n2,\\N".as_slice())
            .unwrap(),
        2
    );
    let before = csv(&db, "t");
    assert_eq!(before, b"id,b,note\r\n1,X'',d\r\n2,\\N,d\r\n");
    let bad = b"id,b\n3,X''\n4,\xff\n";
    assert!(db.import_csv("t", Bytewise(bad.as_slice())).is_err());
    assert_eq!(csv(&db, "t"), before);
}

#[test]
fn dump_restores_conflicting_canonical_index_and_named_constraints() {
    let temp = Temp::new();
    let mut source = temp.open("source");
    source.execute_sql("CREATE TABLE p(id INT PRIMARY KEY,n INT,CONSTRAINT p_check CHECK(n>0)); CREATE UNIQUE INDEX custom_id ON p(id); DROP INDEX p_id_uniq; CREATE INDEX p_id_uniq ON p(n); CREATE TABLE c(n INT,CONSTRAINT link FOREIGN KEY(n) REFERENCES p(id) ON UPDATE CASCADE ON DELETE SET NULL); INSERT INTO p VALUES(1,2); INSERT INTO c VALUES(1)").unwrap();
    let encoded = dump(&source);
    let mut restored = temp.open("restored");
    restored.restore_sql(Bytewise(encoded.as_slice())).unwrap();
    assert_eq!(dump(&restored), encoded);
    restored.execute_sql("UPDATE p SET id=3").unwrap();
    assert_eq!(
        rows(&mut restored, "SELECT n FROM c"),
        vec![vec![Value::Integer(3).encode()]]
    );
    restored.execute_sql("DELETE FROM p").unwrap();
    assert_eq!(
        rows(&mut restored, "SELECT n FROM c"),
        vec![vec![Value::Null.encode()]]
    );
    assert!(restored.execute_sql("INSERT INTO p VALUES(5,-1)").is_err());
}

#[test]
fn read_only_restore_uses_active_snapshot_without_foreign_revalidation() {
    let temp = Temp::new();
    let mut options = Database::default_options();
    options.execution_limits.max_work_steps = 30;
    let mut db = Database::open_with_options(temp.0.join("db"), options).unwrap();
    db.execute_sql("CREATE TABLE p(id INT PRIMARY KEY); CREATE TABLE c(n INT REFERENCES p(id))")
        .unwrap();
    db.begin().unwrap();
    let statement = rusql::parser::parse_statements("INSERT INTO c VALUES(999)")
        .unwrap()
        .remove(0);
    db.execute_deferred(&statement).unwrap();
    let before = dump(&db);
    db.restore_sql("SELECT 1; -- no writes\nSELECT count(*) FROM c".as_bytes())
        .unwrap();
    assert_eq!(dump(&db), before);
    assert!(db.in_transaction());
    assert!(db
        .restore_sql("INSERT INTO p VALUES(1)".as_bytes())
        .is_err());
    assert_eq!(dump(&db), before);
    db.rollback().unwrap();
}

#[test]
fn exports_pin_rows_and_schema_while_another_connection_commits() {
    let temp = Temp::new();
    let mut db = temp.open("db");
    db.execute_sql("CREATE TABLE t(id INT PRIMARY KEY,note TEXT); INSERT INTO t VALUES(1,'old')")
        .unwrap();
    let before = db.snapshot().unwrap();
    let mut pending = Vec::new();
    before.dump_sql(&mut pending).unwrap();
    let mut writer = db.connect().unwrap();
    writer
        .execute_sql("UPDATE t SET note='new'; ALTER TABLE t ADD COLUMN extra INT DEFAULT 7")
        .unwrap();
    let mut after = Vec::new();
    before.dump_sql(&mut after).unwrap();
    assert_eq!(after, pending);
    let mut original_csv = Vec::new();
    before.export_csv("t", &mut original_csv).unwrap();
    assert_eq!(original_csv, b"id,note\r\n1,old\r\n");
    assert_eq!(csv(&db, "t"), b"id,note,extra\r\n1,new,7\r\n");
}

// A source bigger than the record budget without constructing its whole input.
struct RepeatedRecord {
    record: Vec<u8>,
    offset: usize,
    remaining: usize,
}
impl Read for RepeatedRecord {
    fn read(&mut self, output: &mut [u8]) -> io::Result<usize> {
        if self.remaining == 0 || output.is_empty() {
            return Ok(0);
        }
        let n = output.len().min(self.record.len() - self.offset);
        output[..n].copy_from_slice(&self.record[self.offset..self.offset + n]);
        self.offset += n;
        if self.offset == self.record.len() {
            self.offset = 0;
            self.remaining -= 1;
        }
        Ok(n)
    }
}
#[derive(Default)]
struct CountedWrite {
    bytes: usize,
    lines: usize,
}
impl Write for CountedWrite {
    fn write(&mut self, input: &[u8]) -> io::Result<usize> {
        self.bytes += input.len();
        self.lines += input.iter().filter(|&&c| c == b'\n').count();
        Ok(input.len())
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}
#[test]
fn generated_csv_volume_streams_past_record_and_query_output_limits() {
    let temp = Temp::new();
    let mut options = Database::default_options();
    options.limits.max_sql_bytes = 2048;
    options.execution_limits.max_output_rows = 1;
    options.execution_limits.max_output_bytes = 1;
    let mut db = Database::open_with_options(temp.0.join("db"), options).unwrap();
    db.execute_sql("CREATE TABLE t(note TEXT)").unwrap();
    let mut record = vec![b'x'; 1024];
    record.push(b'\n');
    let stream = io::Cursor::new(b"note\n".as_slice()).chain(RepeatedRecord {
        record,
        offset: 0,
        remaining: 2048,
    });
    assert_eq!(db.import_csv("t", stream).unwrap(), 2048);
    let mut sink = CountedWrite::default();
    db.export_csv("t", &mut sink).unwrap();
    assert_eq!(sink.lines, 2049);
    assert_eq!(sink.bytes, 6 + 2048 * 1026);
    let mut sql = CountedWrite::default();
    db.dump_sql(&mut sql).unwrap();
    assert!(sql.bytes > 2 * 1024 * 1024);
    assert!(sql.lines >= 2048);
    assert_eq!(db.snapshot().unwrap().resident_row_count(), 0);
}
