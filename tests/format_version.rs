//! Every committed format golden declares its generation; the current engine
//! reports the newest generation through PRAGMA format_version.
use rusql::{Database, QueryResult, Value};
use std::path::Path;

fn golden_generation(text: &str) -> u32 {
    text.lines()
        .find_map(|line| line.strip_prefix("generation="))
        .and_then(|value| value.trim().parse().ok())
        .expect("golden generation")
}

#[test]
fn golden_format_generations_match_current_version() {
    let mut generations = Vec::new();
    for entry in
        std::fs::read_dir(Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/golden")).unwrap()
    {
        let path = entry.unwrap().path();
        let text = std::fs::read_to_string(&path).unwrap();
        let generation = golden_generation(&text);
        assert!(text.contains("journal=RUSQLW2"), "{}", path.display());
        assert!(text.contains("page=RUSQLPG2"), "{}", path.display());
        assert!(text.contains("manifest=RUSQLP2"), "{}", path.display());
        generations.push(generation);
    }
    generations.sort_unstable();
    let newest = *generations.last().expect("at least one format golden");
    assert_eq!(rusql::FORMAT_VERSION, newest);

    let dir = std::env::temp_dir().join(format!("rusql-format-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir(&dir).unwrap();
    let mut db = Database::open(dir.join("format.db")).unwrap();
    let rows = match db.execute_sql("PRAGMA format_version").unwrap().remove(0) {
        QueryResult::Select { rows, .. } => rows,
        other => panic!("expected rows, got {other:?}"),
    };
    assert_eq!(
        rows,
        vec![vec![Value::Integer(i64::from(rusql::FORMAT_VERSION))]]
    );
    drop(db);
    let _ = std::fs::remove_dir_all(&dir);
}
